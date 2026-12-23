/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A mode for analyzing a hermit run.

use std::cell::Cell;
use std::cmp;
use std::collections::BTreeMap;
use std::fs::File;
use std::num::NonZeroU64;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::bail;
use colored::Colorize;
use detcore::clock_identity::combined_identity;
use detcore::preemptions::PreemptionReader;
use detcore::preemptions::PreemptionRecord;
use detcore::preemptions::boundary_recording::Recording;
use detcore::types::DetTid;
use detcore::types::SchedEvent;
use detcore::util::truncated;
use detcore_model::config::MaybeTimeslice;
use hermit::Error;
use rand::RngExt as _;
use rand::SeedableRng;
use rand_pcg::Pcg64Mcg;
use regex::Regex;
use reverie::PrettyBacktrace;
use reverie::process::ExitStatus;
use reverie::process::Output;

use crate::app::analyze::budget;
use crate::app::analyze::budget::Budget;
use crate::app::analyze::budget::BudgetExpired;
use crate::app::analyze::budget::BudgetKind;
use crate::app::analyze::checkpoint::BisectInterval;
use crate::app::analyze::checkpoint::CHECKPOINT_VERSION;
use crate::app::analyze::checkpoint::Checkpoint;
use crate::app::analyze::checkpoint::FileIdentity;
use crate::app::analyze::checkpoint::Identity;
use crate::app::analyze::checkpoint::IntervalResume;
use crate::app::analyze::checkpoint::Journal;
use crate::app::analyze::checkpoint::Phase;
use crate::app::analyze::checkpoint::PrefixBracket;
use crate::app::analyze::checkpoint::Progress;
use crate::app::analyze::consts::*;
use crate::app::analyze::race_report::TracedReplay;
use crate::app::analyze::races::RacingAccesses;
use crate::app::analyze::races::render_racing_accesses;
use crate::app::analyze::rundata::RunData;
use crate::app::analyze::rundata::TrialEnd;
use crate::app::analyze::stop;
use crate::app::analyze::stop::StopSignals;
use crate::app::analyze::stop::Stopped;
use crate::app::analyze::types::AnalyzeOpts;
use crate::app::analyze::types::ContinuationTimeslice;
use crate::app::analyze::types::ExitStatusConstraint;
use crate::app::analyze::types::PartialReport;
use crate::app::analyze::types::Report;
use crate::app::analyze::types::ReportCriticalEvent;
use crate::app::analyze::verdict::AlternativeTiming;
use crate::app::analyze::verdict::AnalyzeFailure;
use crate::app::analyze::verdict::AnalyzePrecondition;
use crate::app::analyze::verdict::AnalyzeVerdict;
use crate::app::analyze::verdict::PreconditionClass;
use crate::app::analyze::verdict::TimingSetting;
use crate::app::analyze::verdict::Verdict;
use crate::app::analyze::workspace::Retention;
use crate::app::analyze::workspace::Workspace;
use crate::app::analyze::workspace::note;
use crate::app::container::RunTimeoutMarker;
use crate::app::global_opts::GlobalOpts;
use crate::app::logdiff::LogDiffCLIOpts;
use crate::app::run::RunOpts;
use crate::app::schedule_search::Config;
use crate::app::schedule_search::CriticalSchedule;
use crate::app::schedule_search::INEXACT_COUNTER_BRANCH_JITTER;
use crate::app::schedule_search::NoSingleSwap;
use crate::app::schedule_search::SearchStart;
use crate::app::schedule_search::TrialOutcome;
use crate::app::schedule_search::search_for_critical_schedule_observed;

/// Compare only preemptions, not recorded schedules.
fn preempt_files_equal(path1: &Path, path2: &Path) -> bool {
    let mut pr1 = PreemptionReader::new(path1).load_all();
    let mut pr2 = PreemptionReader::new(path2).load_all();
    pr1.preemptions_only();
    pr2.preemptions_only();
    if matches!(pr1.guest_ids(), Some(detcore::GuestIds::Chosen { .. }))
        || matches!(pr2.guest_ids(), Some(detcore::GuestIds::Chosen { .. }))
    {
        if pr1.validate_combined_reserved_inputs(&pr2).is_err() {
            return false;
        }
    } else {
        // Before this field existed, non-Chosen comparisons ignored this
        // unknown JSON member. Keep that exact comparison domain: every old
        // field below still participates, while full data equality elsewhere
        // continues to distinguish opaque metadata for round-trip checks.
        pr2 = pr2.with_reserved_input(pr1.reserved_input().clone());
    }
    pr1 == pr2
}

fn yellow_msg(msg: &str) {
    eprintln!(":: {}", msg.yellow().bold());
}

fn prefix_report_banner(report: &Report) -> String {
    let mut banner =
        "\n------------------------------ hermit analyze report ------------------------------"
            .to_owned();
    if let Some(warning) = &report.branch_counter_warning {
        banner.push('\n');
        banner.push_str(warning);
    }
    banner
}

/// The report's sentence naming the two continuations' recorded schedules,
/// `with` and `without` the deciding event (file names in the workspace).
/// The report outlives a workspace `retention` removes (on stdout, in a
/// `--report-file`), so the sentence then says the files are gone and how to
/// keep them.
fn continuation_files_sentence(
    decision: usize,
    with: &str,
    without: &str,
    retention: Retention,
) -> String {
    let gone = match retention {
        Retention::Keep { .. } => "",
        Retention::Remove => {
            " Analyze removes its workspace when it finishes, so run it again with --keep-tmp \
             to keep these files."
        }
    };
    format!(
        "Event numbers after #{decision} are positions in each continuation's recorded \
         schedule, in the workspace: {with} with the event, {without} without it.{gone}\n"
    )
}

/// What stack1 and stack2 of a `--prefix-search` report are, given the
/// thread the target schedule runs at the deciding event (`chosen`) and the
/// one the scheduler runs there without that event (`instead`, `None` when
/// the run without it ended first). Two threads are a pair whose order
/// decides the outcome. One thread is not a pair at all: the scheduler runs
/// it there either way, so the report says so instead of calling the thread
/// a race with itself.
fn stack_pair_sentences(
    chosen: detcore::types::DetTid,
    instead: Option<detcore::types::DetTid>,
) -> String {
    if instead == Some(chosen) {
        format!(
            "stack1 and stack2 both belong to thread {chosen}: the scheduler runs it at that \
             point with or without the event, so they are not two threads racing.\nWhat the \
             event can change is how thread {chosen} runs from there, not which thread runs: look \
             at what it does before another thread runs, and at that thread.\n"
        )
    } else {
        "stack1 is the thread the target schedule runs at that point; stack2 is the thread that \
         runs there instead when the scheduler continues without chaos.\nThe outcome depends on \
         which of the two runs first: add synchronization that makes the order irrelevant, or \
         that enforces the passing order.\n"
            .to_owned()
    }
}

/// `--minimize`'s knock-outs removed every intervention and the replay still
/// meets the target, so there is no baseline schedule to bisect against.
#[derive(Debug)]
pub struct NothingToKnockOut;

impl std::fmt::Display for NothingToKnockOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "--minimize knocked out every intervention and the run still meets the target, so \
             there is no baseline schedule to bisect against"
        )
    }
}

impl std::error::Error for NothingToKnockOut {}

/// `--minimize`'s baseline: knock interventions out of `record`, the latest
/// first, until `replay(try, knocked_out)` misses the target and returns the
/// run that did; [`NothingToKnockOut`] when none is left. Each knock-out
/// starts from the record the previous one replayed, not from what that run
/// recorded: a run's recording also holds the priority changes chaos makes
/// after the replayed record ends, which every run makes again, so knocking
/// those out never ends.
fn knock_out_until_missed<T>(
    mut record: PreemptionRecord,
    mut replay: impl FnMut(usize, &PreemptionRecord) -> anyhow::Result<Option<T>>,
) -> anyhow::Result<T> {
    for attempt in 1.. {
        let Some(knocked_out) = knock_out_latest(&record) else {
            break;
        };
        if let Some(missed) = replay(attempt, &knocked_out)? {
            return Ok(missed);
        }
        record = knocked_out;
    }
    Err(NothingToKnockOut.into())
}

/// `record` with its latest intervention knocked out, for `--minimize`'s
/// baseline; `None` when it has none left. Threads at the default priority
/// with no change are dropped first: replay gives a thread the record does
/// not name that same priority, and a knock-out that removes a whole thread
/// (once no priority change is left) must not pick one of them, which would
/// change nothing.
fn knock_out_latest(record: &PreemptionRecord) -> Option<PreemptionRecord> {
    let pruned = record.without_default_threads();
    let knocked_out = pruned.with_latest_preempt_removed();
    (knocked_out != pruned).then_some(knocked_out)
}

/// What a partial report says about `--prefix-search`'s `bracket`. Short
/// prefixes miss the target and long ones meet it, so the deciding event
/// lies between the longest prefix known to miss and the shortest known to
/// meet.
fn describe_bracket(bracket: &PrefixBracket) -> String {
    match (bracket.misses, bracket.meets) {
        // The empty prefix meets the target: scheduler-alone evidence, not a
        // range of events, and no event comes before it.
        (_, Some(0)) => format!(
            "The prefix search had found that replaying none of the target schedule's {} events \
             meets the target ({}), continuing without chaos {}: there the target is reproduced \
             without the target schedule, which localizes no event.\n",
            bracket.events,
            bracket.meets_run.as_deref().unwrap_or("a trial"),
            bracket.continuation,
        ),
        (Some(misses), Some(meets)) => format!(
            "The prefix search's bracket, continuing without chaos {}: replaying the first \
             {misses} of the target schedule's {} events misses the target ({}), and replaying \
             the first {meets} meets it ({}). The deciding event is one of events #{misses} to \
             #{} ({} events), assuming, as the search does, that the outcome changes once along \
             the schedule.\n",
            bracket.continuation,
            bracket.events,
            bracket.misses_run.as_deref().unwrap_or("a trial"),
            bracket.meets_run.as_deref().unwrap_or("a trial"),
            meets - 1,
            meets - misses,
        ),
        (None, Some(meets)) => format!(
            "The prefix search had found that replaying the first {meets} of the target \
             schedule's {} events meets the target ({}), continuing without chaos {}, but no \
             shorter prefix whose trial finished and missed it yet: the deciding event is one \
             of events #0 to #{}.\n",
            bracket.events,
            bracket.meets_run.as_deref().unwrap_or("a trial"),
            bracket.continuation,
            meets - 1,
        ),
        (misses, None) => format!(
            "The prefix search had not yet found a prefix of the target schedule's {} events \
             whose replay meets the target, continuing without chaos {}{}.\n",
            bracket.events,
            bracket.continuation,
            misses.map_or_else(String::new, |misses| format!(
                "; replaying the first {misses} misses it ({})",
                bracket.misses_run.as_deref().unwrap_or("a trial")
            )),
        ),
    }
}

/// `name`, an environment variable's name, as text that keeps every byte, so
/// that two names never become one: as it is when it is UTF-8 without a
/// backslash, and otherwise with each byte outside printable ASCII written
/// `\xNN` and a backslash or quote escaped (`escape_ascii`), which always
/// leaves a backslash in it.
fn environment_name(name: &std::ffi::OsStr) -> String {
    match name.to_str() {
        Some(text) if !text.contains('\\') => text.to_owned(),
        _ => std::os::unix::ffi::OsStrExt::as_bytes(name)
            .escape_ascii()
            .to_string(),
    }
}

/// The command line that continues this analysis in `workspace`: this
/// invocation's own ([`resume_command_from`]).
fn resume_command(workspace: &Path) -> String {
    resume_command_from(std::env::args_os().collect(), workspace)
}

/// The index in `args`, a `hermit` command line, of its subcommand: the first
/// argument that is neither one of hermit's own options nor the value one
/// takes, as hermit's parser defines them (`crate::app::Args`). In `hermit
/// --log-file analyze analyze ...` it is the second `analyze`. `None` when
/// there is none before a `--`.
fn subcommand_index(args: &[std::ffi::OsString]) -> Option<usize> {
    let command = <crate::app::Args as clap::CommandFactory>::command();
    let takes_value =
        |arg: Option<&clap::Arg>| arg.is_some_and(|arg| arg.get_action().takes_values());
    let mut index = 1;
    while index < args.len() {
        // An option is text; anything else is the subcommand's place.
        let Some(arg) = args[index].to_str() else {
            return Some(index);
        };
        if arg == "--" {
            return None;
        }
        let value_follows = if let Some(long) = arg.strip_prefix("--") {
            !long.contains('=')
                && takes_value(command.get_arguments().find(|candidate| {
                    candidate
                        .get_long_and_visible_aliases()
                        .is_some_and(|names| names.contains(&long))
                }))
        } else if let Some(shorts) = arg.strip_prefix('-').filter(|shorts| !shorts.is_empty()) {
            // A cluster of short options: the first that takes a value takes
            // the rest of the cluster, or the next argument when it ends it.
            let mut rest = shorts.chars();
            let mut follows = false;
            while let Some(short) = rest.next() {
                if takes_value(command.get_arguments().find(|candidate| {
                    candidate
                        .get_short_and_visible_aliases()
                        .is_some_and(|shorts| shorts.contains(&short))
                })) {
                    follows = rest.as_str().is_empty();
                    break;
                }
            }
            follows
        } else {
            return Some(index);
        };
        index += if value_follows { 2 } else { 1 };
    }
    None
}

/// `arg` as one word of a shell command: shell-quoted when it is UTF-8, and
/// otherwise in bash's `$'...'` form, each byte outside printable ASCII as
/// `\xNN`, so that no byte is lost.
fn shell_word(arg: &std::ffi::OsStr) -> String {
    match arg.to_str() {
        Some(text) => shell_words::quote(text).into_owned(),
        None => format!(
            "$'{}'",
            std::os::unix::ffi::OsStrExt::as_bytes(arg)
                .iter()
                .map(|&byte| match byte {
                    b'\'' => "\\'".to_owned(),
                    b'\\' => "\\\\".to_owned(),
                    0x20..=0x7e => char::from(byte).to_string(),
                    _ => format!("\\x{byte:02x}"),
                })
                .collect::<String>()
        ),
    }
}

/// `args`, a command line that runs `hermit analyze`, with
/// `--resume=WORKSPACE` in place of any `--resume` among analyze's own
/// options: those after the subcommand ([`subcommand_index`]) and before the
/// first `--` after it, in either the split or the equals form. Everything
/// else, hermit's own options before the subcommand and from that `--` on
/// the `hermit run` arguments and the guest's, is kept as it is, a guest's
/// own `--resume` among them, byte for byte ([`shell_word`]).
fn resume_command_from(mut args: Vec<std::ffi::OsString>, workspace: &Path) -> String {
    let start = subcommand_index(&args).map_or(args.len(), |at| at + 1);
    let mut end = args[start..]
        .iter()
        .position(|arg| arg.as_os_str() == "--")
        .map_or(args.len(), |at| start + at);
    let mut index = start;
    while index < end {
        let arg = args[index].to_str();
        if arg == Some("--resume") {
            let taken = 2.min(end - index);
            args.drain(index..index + taken);
            end -= taken;
        } else if arg.is_some_and(|arg| arg.starts_with("--resume=")) {
            args.remove(index);
            end -= 1;
        } else {
            index += 1;
        }
    }
    let mut resume = std::ffi::OsString::from("--resume=");
    resume.push(workspace.as_os_str());
    args.insert(start, resume);
    args.iter()
        .map(|arg| shell_word(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The guest program `program` on the host: as it is when it names a path,
/// else found on `PATH`. `None` when it is not there.
fn find_program(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return program.is_file().then(|| program.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    })
}

/// The default search's interval, kept in the workspace as it narrows: the
/// side that changed is written again, and the progress (`checkpoint`)
/// names both.
struct IntervalFiles {
    paths: [PathBuf; 2],
    /// The digest of the schedule each file holds (`events_digest`).
    written: [Option<String>; 2],
}

/// The sha256 that `IntervalResume` keeps of the schedules `lists`: of each
/// one's length and events as `std::hash::Hash` writes them, streamed
/// rather than collected, since a schedule can hold millions of events.
fn events_digest(lists: &[&[SchedEvent]]) -> String {
    /// Collects what `Hash` writes.
    struct Sink<'a>(&'a mut Vec<u8>);
    impl std::hash::Hasher for Sink<'_> {
        fn write(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }
        fn finish(&self) -> u64 {
            0
        }
    }
    struct Stream<'a> {
        lists: std::slice::Iter<'a, &'a [SchedEvent]>,
        events: std::slice::Iter<'a, SchedEvent>,
        buf: Vec<u8>,
        at: usize,
    }
    impl std::io::Read for Stream<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            use std::hash::Hash as _;
            if self.at == self.buf.len() {
                self.buf.clear();
                self.at = 0;
                while self.buf.len() < 1 << 16 {
                    match self.events.next() {
                        Some(event) => event.hash(&mut Sink(&mut self.buf)),
                        None => match self.lists.next() {
                            Some(list) => {
                                list.len().hash(&mut Sink(&mut self.buf));
                                self.events = list.iter();
                            }
                            None => break,
                        },
                    }
                }
            }
            let n = out.len().min(self.buf.len() - self.at);
            out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }
    let stream = Stream {
        lists: lists.iter(),
        events: [].iter(),
        buf: Vec::new(),
        at: 0,
    };
    detcore::Digest::digest_reader(stream)
        .expect("reading from memory does not fail")
        .to_string()
}

/// Where the default search stands, besides its interval: what
/// `IntervalResume` keeps.
#[derive(Clone)]
struct SearchState {
    endpoints: String,
    event_level: bool,
    trials: usize,
}

impl IntervalFiles {
    fn new(workspace: &Path) -> Self {
        Self {
            paths: [
                workspace.join("interval_passing").with_extension(SCHED_EXT),
                workspace.join("interval_failing").with_extension(SCHED_EXT),
            ],
            written: [None, None],
        }
    }

    /// Record the interval `passing`, `failing`, at the start of `pass`
    /// with its edit and swap `distances` and the search's `state`, or
    /// before the first pass. Each file is replaced whole (written aside,
    /// then renamed), and the progress names the interval only after both.
    fn record(
        &mut self,
        opts: &AnalyzeOpts,
        pass: Option<usize>,
        [passing, failing]: [&[SchedEvent]; 2],
        distances: Option<(usize, usize)>,
        state: Option<SearchState>,
    ) {
        let mut hashes = [String::new(), String::new()];
        let mut whole = true;
        for (slot, events) in [passing, failing].into_iter().enumerate() {
            let hash = events_digest(&[events]);
            hashes[slot] = hash.clone();
            if self.written[slot].as_ref() == Some(&hash) {
                continue;
            }
            let path = &self.paths[slot];
            let aside = path.with_extension("partial");
            let written = opts
                .write_trial_schedule_from(events.to_vec(), &[], &aside)
                .and_then(|()| Ok(std::fs::rename(&aside, path)?));
            match written {
                Ok(()) => self.written[slot] = Some(hash),
                Err(error) => {
                    whole = false;
                    self.written[slot] = None;
                    note(&format!(
                        ":: cannot write the search's interval to {}: {error:#}",
                        path.display()
                    ))
                }
            }
        }
        let common_prefix = passing
            .iter()
            .zip(failing)
            .take_while(|(first, second)| first == second)
            .count();
        opts.progress.interval(BisectInterval {
            pass,
            edit_distance: distances.map(|(edit, _)| edit),
            swap_distance: distances.map(|(_, swap)| swap),
            passing: self.paths[0].clone(),
            passing_events: passing.len(),
            failing: self.paths[1].clone(),
            failing_events: failing.len(),
            common_prefix,
            passing_event: passing.get(common_prefix).map(ToString::to_string),
            failing_event: failing.get(common_prefix).map(ToString::to_string),
            resume: state.filter(|_| whole).map(|state| IntervalResume {
                endpoints: state.endpoints,
                passing_hash: hashes[0].clone(),
                failing_hash: hashes[1].clone(),
                event_level: state.event_level,
                trials: state.trials,
            }),
        });
    }
}

/// How the last trial of each prefix ended, per continuation: it met the
/// target or missed it, since a trial that does not finish ends the search.
type Ends = BTreeMap<(usize, MaybeTimeslice), TrialEnd>;

/// `--prefix-search`'s bracket at `continuation` over a schedule of
/// `events` events, from each prefix's last trial (`ends`) and the run that
/// was (`runs`).
fn prefix_bracket(
    ends: &Ends,
    runs: &BTreeMap<(usize, MaybeTimeslice), String>,
    continuation: MaybeTimeslice,
    events: usize,
) -> PrefixBracket {
    let at = |end: TrialEnd| {
        ends.iter()
            .filter(move |((_, timeslice), ended)| *timeslice == continuation && **ended == end)
            .map(|((prefix, _), _)| *prefix)
    };
    let meets = at(TrialEnd::Met).min();
    let below = meets.unwrap_or(usize::MAX);
    let misses = at(TrialEnd::Missed).filter(|&prefix| prefix < below).max();
    let run = |prefix: Option<usize>| {
        prefix.and_then(|prefix| runs.get(&(prefix, continuation)).cloned())
    };
    PrefixBracket {
        events,
        continuation: describe_continuation(continuation),
        misses,
        misses_run: run(misses),
        meets,
        meets_run: run(meets),
    }
}

/// The result of `--prefix-search`: replaying the first `decision` events of
/// `schedule` and then scheduling without chaos, with timeslices of
/// `continuation`, misses the target, while replaying event `decision` too
/// meets it.
pub struct PrefixDecision {
    pub schedule: PreemptionRecord,
    pub decision: usize,
    pub continuation: MaybeTimeslice,
}

/// The outcome and recorded schedule of a trial that completed.
struct CompletedScheduleTrial {
    target_met: bool,
    schedule: Vec<SchedEvent>,
}

/// Keep the run's typed failure and its diagnostic files; neither a partial
/// schedule nor a captured stack establishes a completed program outcome.
fn incomplete_trial(error: Error, root: &Path) -> Error {
    let remedy = if error.downcast_ref::<RunTimeoutMarker>().is_some() {
        "If the guest should terminate, raise the applicable bound named in the error: \
         for hermit analyze's trial bound, increase --trial-timeout; for a run timeout, \
         use a larger --timeout in the run arguments. The smaller configured bound still \
         applies. Otherwise investigate why the replay does not finish."
    } else if error
        .downcast_ref::<crate::app::container::PolicyRefusal>()
        .is_some()
    {
        "Inspect the named refusal and trial diagnostics; use a supported operation or \
         configuration before retrying. A refusal cannot establish a target or baseline outcome."
    } else {
        "Resolve the reported run error before retrying analysis."
    };
    error.context(format!(
        "analysis trial did not complete, so no program outcome was established. \
         Trial files are retained with prefix {}. {remedy}",
        root.display()
    ))
}

/// The coarsest timeslice `--continuation-timeslice=auto` tries, in virtual
/// nanoseconds: `hermit run`'s default `--max-timeslice` (200 ms).
pub const COARSEST_CONTINUATION_TIMESLICE: NonZeroU64 = NonZeroU64::new(200_000_000).unwrap();

/// The continuation timeslices `--continuation-timeslice=auto` tries, in
/// order, for a run whose own maximum is `run`: that, then
/// [`COARSEST_CONTINUATION_TIMESLICE`] if it is coarser. Never a shorter one:
/// a trial's `--max-timeslice` also ends the replayed prefix's slices that
/// its schedule does not end, so a shorter one would change the prefix. A run
/// without PMU timeslices (`None`) continues as it is.
fn continuation_candidates(run: MaybeTimeslice) -> Vec<MaybeTimeslice> {
    let Some(run) = run else {
        return vec![None];
    };
    let mut candidates = vec![Some(run), Some(run.max(COARSEST_CONTINUATION_TIMESLICE))];
    candidates.dedup();
    candidates
}

/// What the endpoint trials of a prefix search showed for one continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Continuation {
    /// Replaying none of the schedule misses the target, and replaying all
    /// of it meets it: a search can find the event in between that decides.
    Usable,
    /// The scheduler alone, replaying none of the schedule, meets the target.
    MeetsTargetAlone,
    /// Replaying the whole schedule finished and missed the target.
    ReplayMisses,
}

/// Check the two endpoint trials of a prefix search over `len` events, each
/// a completed outcome: whether the trial met the target.
fn check_continuation(
    len: usize,
    mut trial: impl FnMut(usize) -> anyhow::Result<bool>,
) -> anyhow::Result<Continuation> {
    if len == 0 {
        bail!(
            "the target schedule is empty: there is no scheduling event to locate with a prefix search"
        );
    }
    if trial(0)? {
        return Ok(Continuation::MeetsTargetAlone);
    }
    Ok(if trial(len)? {
        Continuation::Usable
    } else {
        Continuation::ReplayMisses
    })
}

/// Pick the first of `candidates` (continuation timeslices) whose endpoint
/// trials allow a prefix search over `len` events, each candidate's trials
/// run by `trial(prefix, timeslice)`. When none does, the error says what
/// each one showed and what to do instead.
fn choose_continuation(
    candidates: &[MaybeTimeslice],
    len: usize,
    mut trial: impl FnMut(usize, MaybeTimeslice) -> anyhow::Result<bool>,
) -> anyhow::Result<MaybeTimeslice> {
    let mut outcomes = Vec::new();
    for &timeslice in candidates {
        match check_continuation(len, |prefix| trial(prefix, timeslice))? {
            Continuation::Usable => return Ok(timeslice),
            outcome => {
                eprintln!(
                    ":: Continuing without chaos {}, {}",
                    describe_continuation(timeslice),
                    describe_outcome(outcome)
                );
                outcomes.push((timeslice, outcome));
            }
        }
    }
    let alone: Vec<String> = outcomes
        .iter()
        .filter(|(_, outcome)| *outcome == Continuation::MeetsTargetAlone)
        .map(|(timeslice, _)| describe_continuation(*timeslice))
        .collect();
    // Only the empty prefix ran at each of these continuations, and prefix
    // outcomes need not be monotone: a longer prefix can still miss the
    // target. So the verdict states what those trials observed, not that no
    // event or chaos decision matters.
    if let (true, Some(&(first, _))) = (alone.len() == outcomes.len(), outcomes.first()) {
        // A completed analysis, not a failure (`AnalyzeVerdict`).
        return Err(AnalyzeVerdict::reproduced_without_schedule(
            format!(
                "the target is reproduced without the target schedule: replaying none of the \
                 target schedule and then scheduling without chaos, the scheduler alone already \
                 meets the target criteria {}. So no continuation gives the prefix search a miss \
                 to bisect against, and it localizes no event here. Only that empty prefix was \
                 tried; a longer prefix may still miss the target. Each such trial reproduces \
                 the target outcome while replaying nothing: the reproducer of the first one \
                 (prefix_round_001.repro in the workspace) reruns it. To bisect against a run \
                 that misses the target instead, pass --continuation-timeslice with a timeslice \
                 at which the scheduler alone misses it, or use the default search with a \
                 passing --run2-seed.",
                alone.join(" and ")
            ),
            first,
        )
        .into());
    }
    let remedy = "Schedule replay does not reproduce this run where replaying the whole target \
                  schedule misses the target; check that the target run replays (--selfcheck).";
    Err(AnalyzePrecondition::no_prefix_continuation(format!(
        "no continuation allows a prefix search: {}. {remedy} The default search with a \
         passing --run2-seed needs no continuation.",
        outcomes
            .iter()
            .map(|(timeslice, outcome)| format!(
                "{} {}",
                describe_continuation(*timeslice),
                describe_outcome(*outcome)
            ))
            .collect::<Vec<_>>()
            .join("; ")
    ))
    .into())
}

/// Whether the bisection's `error` says that it has not established an exact
/// one-swap pair of schedules with opposite outcomes ([`NoSingleSwap`]): a
/// prefix search, which needs no baseline, then searches for a decision
/// within the failing schedule.
fn no_swap_separates(error: &Error) -> bool {
    error.downcast_ref::<NoSingleSwap>().is_some()
}

/// `error` from bisecting analyze's own endpoints, pointing an endpoint that
/// did not reproduce its outcome at replay: analyze recorded both endpoints
/// itself, so Hermit's replay, or the host's branch counter, did not
/// reproduce the run.
fn point_endpoint_misses_at_replay(error: Error) -> Error {
    match error.downcast::<AnalyzePrecondition>() {
        Ok(precondition)
            if matches!(
                precondition.class,
                PreconditionClass::TargetNotReproduced | PreconditionClass::BaselineNotReproduced
            ) =>
        {
            precondition
                .with_hint(
                    "Analyze recorded this endpoint itself, so its replay did not reproduce \
                     the run: --selfcheck checks that the target run replays, and `hermit \
                     host-capabilities` whether this host's branch counter is exact.",
                )
                .into()
        }
        Ok(precondition) => precondition.into(),
        Err(error) => error,
    }
}

/// How analyze goes on after bisecting its own endpoints
/// ([`own_bisection_end`]).
enum OwnBisectionEnd {
    /// The critical pair, to report.
    Critical(CriticalSchedule),
    /// The bisection has not established an exact one-swap pair of schedules
    /// with opposite outcomes (the error says why): a prefix search, which
    /// needs no baseline, searches for a decision within the failing schedule.
    SearchPrefixes(Error),
}

/// What the bisection of analyze's own endpoints, `bisected`, leads to. An
/// endpoint that did not reproduce is pointed at replay
/// ([`point_endpoint_misses_at_replay`]); any other error ends the analysis.
fn own_bisection_end(
    bisected: anyhow::Result<CriticalSchedule>,
) -> anyhow::Result<OwnBisectionEnd> {
    match bisected {
        Ok(critical) => Ok(OwnBisectionEnd::Critical(critical)),
        Err(error) if no_swap_separates(&error) => Ok(OwnBisectionEnd::SearchPrefixes(error)),
        Err(error) => Err(point_endpoint_misses_at_replay(error)),
    }
}

/// --selfcheck's conclusion from its rerun of the target: whether it met the
/// target, whether its log matched, and (checked last) whether it recorded
/// the preemptions it replayed. Any difference is replay not reproducing,
/// Hermit's or the host's, and a failure (`AnalyzeFailure`), not an input
/// analyze cannot use.
fn selfcheck_conclusion(
    rerun_matched: bool,
    logs_agree: bool,
    fixed_point: impl FnOnce() -> Result<(), String>,
) -> anyhow::Result<()> {
    const HOST: &str = "`hermit host-capabilities` reports whether this host's branch counter \
                        is exact.";
    let difference = if !rerun_matched {
        "First run matched criteria but second run did not.".to_string()
    } else if !logs_agree {
        "Log differences found, aborting because --selfcheck requires perfect reproducibility \
         of the target run!"
            .to_string()
    } else if let Err(difference) = fixed_point() {
        difference
    } else {
        return Ok(());
    };
    Err(AnalyzeFailure::ReplayNotReproducible(format!("{difference} {HOST}")).into())
}

/// `args` without the option `name`, as `name=VALUE` or as `name` and its
/// value, before any `--` that starts the guest command, whose arguments are
/// kept as they are.
fn without_option(args: &[String], name: &str) -> Vec<String> {
    let mut kept = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            kept.push(arg.clone());
            kept.extend(iter.cloned());
            break;
        }
        if arg == name {
            iter.next();
        } else if !arg
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('='))
        {
            kept.push(arg.clone());
        }
    }
    kept
}

/// "at a 200000000 ns timeslice", or "without PMU timeslices".
pub(super) fn describe_continuation(timeslice: MaybeTimeslice) -> String {
    match timeslice {
        Some(nanos) => format!("at a {nanos} ns timeslice"),
        None => "without PMU timeslices".to_owned(),
    }
}

fn describe_outcome(outcome: Continuation) -> &'static str {
    match outcome {
        Continuation::Usable => "a prefix search can run",
        Continuation::MeetsTargetAlone => {
            "the scheduler alone, replaying none of the target schedule, meets the target"
        }
        Continuation::ReplayMisses => "replaying the whole target schedule misses the target",
    }
}

/// The binary search of `--prefix-search` over a schedule of `len` events
/// whose endpoints [`check_continuation`] found usable: returns `k` such that
/// the prefix of `k` events misses the target and the prefix of `k + 1` meets
/// it. Uses about log2(len) trials.
fn search_prefix_boundary(
    len: usize,
    mut meets_target: impl FnMut(usize) -> anyhow::Result<bool>,
) -> anyhow::Result<usize> {
    let (mut passing, mut failing) = (0, len);
    while failing - passing > 1 {
        let mid = passing + (failing - passing) / 2;
        if meets_target(mid)? {
            failing = mid;
        } else {
            passing = mid;
        }
    }
    Ok(passing)
}

/// Why the critical pair a search settled on may not be a race, if there is a reason.
///
/// Swapping two events of one thread is no interleaving any execution can take, so
/// the outcome change at such a pair comes from the replay falling off the schedule.
fn critical_pair_caveat(crit: &CriticalSchedule) -> Option<String> {
    let index = crit.critical_event_index;
    let schedule = &crit.failing_schedule;
    let same_thread =
        index > 0 && index < schedule.len() && schedule[index - 1].dettid == schedule[index].dettid;
    if !same_thread {
        return None;
    }
    Some(format!(
        "the critical events #{} and #{index} both belong to thread {}, so swapping them is \
         not an interleaving and this pair is not a race.",
        index - 1,
        schedule[index].dettid,
    ))
}

/// How long one thread runs from an event on, in one schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slice {
    /// Its events, from the first one on.
    events: usize,
    /// The retired conditional branches among them.
    branches: u64,
    /// The event at which another thread runs next, and that thread; `None`
    /// if none does before the schedule ends.
    next: Option<(usize, DetTid)>,
}

/// The name [`continued_record`]'s refusal starts with.
const UNATTACHED_CHECKPOINTS: &str = "HERMIT_CONTINUATION_CHECKPOINTS_UNATTACHED";

/// A record that replays `continued`, the schedule a completed prefix trial
/// of the first `len` events of `schedule` realized (recorded at
/// `continued_path`), under the callback checkpoints of that prefix: a replay
/// records none of its own, but its replayed part ended its slices where the
/// recording did.
///
/// A checkpoint attaches where its thread's event counts add up to the
/// progress it recorded ([`PreemptionRecord::with_schedule`]). A completed
/// trial can still have replayed the prefix with other counts (a count-only
/// mismatch is soft, and a branch counter that miscounts can cause one), and
/// then a checkpoint has no event endpoint. That is a refusal, before any
/// replay of the record: replayed without the checkpoints, `continued` need
/// not end the prefix's slices where the search's trial did, so a stack taken
/// from it could come from no run the search made. The error names the
/// recorded continuation, which stays in the workspace for diagnosis.
fn continued_record(
    schedule: &PreemptionRecord,
    len: usize,
    continued: &[SchedEvent],
    continued_path: &Path,
) -> anyhow::Result<PreemptionRecord> {
    let prefix = schedule.schedule_prefix(len);
    if let Some(record) = prefix.with_schedule(continued.to_vec()) {
        return Ok(record);
    }
    let expected = prefix.schedevents();
    let drift = expected
        .iter()
        .zip(continued)
        .position(|(expected, ran)| expected != ran)
        .map_or_else(String::new, |index| {
            format!(
                "; its event #{index} is {}, where the prefix has {}",
                continued[index], expected[index]
            )
        });
    Err(
        anyhow::Error::new(crate::app::container::PolicyRefusal).context(format!(
            "{UNATTACHED_CHECKPOINTS}: analysis cannot replay the completed continuation recorded \
             at {} under the callback checkpoints of the target schedule's first {len} events: \
             they do not attach to its events{drift}. A checkpoint attaches where its thread's \
             event counts add up to the progress it recorded, so a continuation that replayed \
             those events with other counts (a soft count mismatch, as on a branch counter that \
             fails validation) leaves it no event endpoint. Without the checkpoints a replay need \
             not end the continuation's slices where the search's trial did, so no stack is taken \
             from one and no opposite-outcome pair was established. The recorded continuation \
             and its trial files are kept in the workspace; inspect them and stabilize replay \
             before retrying analysis.",
            continued_path.display()
        )),
    )
}

/// How many events of the search's schedule keep their callback
/// checkpoints in a race candidate's check of the `role` run: that run's own
/// prefix (the baseline replayed one event fewer than the target's `len`),
/// up to `unchanged`, where the edit starts.
fn check_prefix_len(len: usize, role: &str, unchanged: usize) -> usize {
    let own = if role == "baseline" {
        len.saturating_sub(1)
    } else {
        len
    };
    own.min(unchanged)
}

/// The record a race candidate's check replays: `recorded`'s first
/// `unchanged` events with their callback checkpoints, and `edited` (which
/// starts with those events) as its schedule. Refused when the checkpoints do
/// not fit the edited events, never replayed as a bare schedule: without them
/// the unchanged events would not end their slices where the run did, and the
/// check would measure another run than the one it names. The refusal is a
/// [`PolicyRefusal`](crate::app::container::PolicyRefusal) named
/// `HERMIT_CANDIDATE_CHECK_CHECKPOINTS` (docs/ERROR_CATALOG.md); it is the
/// check's error, which its report names, and the analysis goes on.
fn candidate_check_record(
    recorded: &PreemptionRecord,
    unchanged: usize,
    edited: &[SchedEvent],
) -> anyhow::Result<PreemptionRecord> {
    recorded
        .schedule_prefix(unchanged)
        .with_schedule(edited.to_vec())
        .ok_or_else(|| {
            anyhow::Error::new(crate::app::container::PolicyRefusal).context(format!(
                "HERMIT_CANDIDATE_CHECK_CHECKPOINTS: the callback checkpoints of the recording's \
                 first {unchanged} events do not fit the edited schedule, and replaying it without \
                 them would not follow the run it checks"
            ))
        })
}

/// Refuse the search when `run`, a `--prefix-search` trial that replayed the
/// first `len` events of the target schedule, cannot be shown to have followed
/// them to their end.
///
/// The search bisects on whether each trial met the target, which tells about
/// a prefix only if the trial's replay ran that prefix. Trials replay
/// leniently, counting departures and going on (`RunData::with_schedule_replay_from`),
/// so a trial that departed still completes with an outcome, from some other
/// schedule. Its run summary counts the departures (`schedevent_desynced`),
/// says what the count holds (`desync_sources`), and places them in the record
/// (`desync_notes`, by `record_event`). The first of these steps that applies
/// decides:
///
/// 0. no summary, or one that cannot be read or parsed: refuse;
/// 1. a note placed before `len`, of any kind, a count-only (soft) one
///    included, or a note the record gives no place: refuse, naming the first
///    (placed notes by place, then unplaced ones);
/// 2. no departure counted: the trial followed its prefix;
/// 3. a count without its sources, as a summary written before them has none:
///    refuse;
/// 4. sources that do not add up to the count, or whose sum overflows: refuse;
/// 5. a source whose counted departures its notes do not place: refuse,
///    naming the source and both numbers. Schedule events are placed by the
///    note of the first, every later one lying at or after it in the record;
///    recorded background starts the replay passed, by the entries of the
///    untaken-starts note that have `passed_at`; unrecorded background starts,
///    by one note each;
/// 6. otherwise every counted departure lies at or after `len` and concerns no
///    event of the prefix: the trial followed it.
///
/// A refusal names what it found: a decision past a departure would name an
/// event the trials did not reproduce.
fn refuse_a_departed_prefix_trial(run: &RunData, len: usize) -> anyhow::Result<()> {
    let path = run
        .runopts
        .summary_json
        .clone()
        .with_context(|| format!("prefix trial {} wrote no run summary", run.name()))?;
    let summary: detcore_model::summary::RunSummary =
        serde_json::from_slice(&std::fs::read(&path).with_context(|| {
            format!(
                "cannot read prefix trial {}'s run summary {}, so whether it followed its prefix \
                 is unknown",
                run.name(),
                path.display()
            )
        })?)
        .with_context(|| {
            format!(
                "cannot parse prefix trial {}'s run summary {}",
                run.name(),
                path.display()
            )
        })?;
    let within = |event: u64| usize::try_from(event).is_ok_and(|event| event < len);
    let first = summary
        .desync_notes
        .iter()
        .filter(|note| note.record_event.is_none_or(within))
        .min_by_key(|note| (note.record_event.is_none(), note.record_event));
    let Some(note) = first else {
        if summary.schedevent_desynced == 0 {
            return Ok(());
        }
        return match unplaced_departures(&summary) {
            Some(unplaced) => Err(AnalyzeFailure::ReplayNotReproducible(format!(
                "prefix trial {} replayed the first {len} events of the target schedule, and its \
                 summary {unplaced}, so it cannot be shown to have followed them. Its outcome is \
                 not shown to be that prefix's, so no deciding event was established. The \
                 trial's summary is kept at {}; stabilize replay (--selfcheck) before retrying \
                 analysis.",
                run.name(),
                path.display()
            ))
            .into()),
            None => Ok(()),
        };
    };
    let departure = format!(
        "{} ({:?}{}): {}",
        note.record_event.map_or_else(
            || "a place the record does not give".to_owned(),
            |event| format!("record event #{event}")
        ),
        note.kind,
        note.thread
            .map_or_else(String::new, |thread| format!(", thread {thread}")),
        note.message
    );
    Err(AnalyzeFailure::ReplayNotReproducible(format!(
        "prefix trial {} replayed the first {len} events of the target schedule and left them \
         at {departure}. Its outcome is not that prefix's, so no deciding event was established: \
         a decision past the first departure would name an event the trials did not reproduce. \
         Every departure before the prefix's end refuses, a count-only (soft) one included, so \
         on a host whose branch counter is not exact the search refuses where it once named an \
         event. The trial's summary is kept at {}; stabilize replay (--selfcheck) before \
         retrying analysis.",
        run.name(),
        path.display()
    ))
    .into())
}

/// Why `summary`, which counts departures and places none before the prefix's
/// end, still cannot show that its trial followed the prefix (steps 3 to 5 of
/// [`refuse_a_departed_prefix_trial`]), as what follows "its summary"; `None`
/// when its notes place every counted departure, all at or after the prefix's
/// end (step 6).
fn unplaced_departures(summary: &detcore_model::summary::RunSummary) -> Option<String> {
    use detcore_model::summary::DesyncKind;
    let count = summary.schedevent_desynced;
    let Some(sources) = summary.desync_sources else {
        return Some(format!(
            "counts {count} departures but does not say what they were: it gives no desync \
             sources, as a summary written before them does not"
        ));
    };
    // Summed with checked additions: a sum past `u64::MAX` equals no count, and
    // refuses by name rather than wrapping into a match or panicking.
    let Some(attributed) = sources
        .schedule_events
        .checked_add(sources.passed_background_starts)
        .and_then(|sum| sum.checked_add(sources.unrecorded_background_starts))
    else {
        return Some(format!(
            "gives desync sources whose sum overflows ({} schedule events, {} passed recorded \
             background starts, {} unrecorded background starts)",
            sources.schedule_events,
            sources.passed_background_starts,
            sources.unrecorded_background_starts
        ));
    };
    if attributed != count {
        return Some(format!(
            "gives a desync count of {count} that is not the sum of its sources ({} schedule \
             events, {} passed recorded background starts, {} unrecorded background starts)",
            sources.schedule_events,
            sources.passed_background_starts,
            sources.unrecorded_background_starts
        ));
    }
    let schedule_noted = summary
        .desync_notes
        .iter()
        .any(|note| note.kind == DesyncKind::ScheduleEvent);
    let passed_noted = summary
        .desync_notes
        .iter()
        .filter(|note| note.kind == DesyncKind::UntakenBackgroundStarts)
        .flat_map(|note| &note.background_starts)
        .filter(|start| start.passed_at.is_some())
        .count() as u64;
    let unrecorded_noted = summary
        .desync_notes
        .iter()
        .filter(|note| note.kind == DesyncKind::UnrecordedBackgroundStart)
        .count() as u64;
    // The note of the first schedule event places every later one, which lies
    // at or after it in the record.
    for (source, counted, placed) in [
        (
            "schedule events",
            sources.schedule_events,
            if schedule_noted {
                sources.schedule_events
            } else {
                0
            },
        ),
        (
            "passed recorded background starts",
            sources.passed_background_starts,
            passed_noted,
        ),
        (
            "unrecorded background starts",
            sources.unrecorded_background_starts,
            unrecorded_noted,
        ),
    ] {
        if counted != placed {
            return Some(format!(
                "does not place every departure it counts: {source} counted: {counted}, placed \
                 by its notes: {placed}"
            ));
        }
    }
    None
}

/// The run of `thread`'s events in `schedule` from event `from` on.
fn slice_from(schedule: &[SchedEvent], from: usize, thread: DetTid) -> Slice {
    let mut slice = Slice {
        events: 0,
        branches: 0,
        next: None,
    };
    for (index, event) in schedule.iter().enumerate().skip(from) {
        if event.dettid != thread {
            slice.next = Some((index, event.dettid));
            break;
        }
        slice.events += 1;
        if event.op == detcore_model::schedule::Op::Branch {
            slice.branches += u64::from(event.count);
        }
    }
    slice
}

/// Whether two stacks have the same frames, whichever threads they belong
/// to.
fn same_frames(first: &PrettyBacktrace, second: &PrettyBacktrace) -> bool {
    first.iter().eq(second.iter())
}

/// The events at which the deciding thread's slice ends in the continuation
/// with the deciding event and in the one without it, when the stacks of the
/// threads that run next (`next_stacks`) tell nothing apart: both captured,
/// with the same frames (often threads just started, at their first
/// instruction). `None` otherwise.
fn slice_end_events(
    with: &Slice,
    without: &Slice,
    next_stacks: [Option<&PrettyBacktrace>; 2],
) -> Option<[usize; 2]> {
    match (next_stacks, with.next, without.next) {
        ([Some(first), Some(second)], Some((with_next, _)), Some((without_next, _)))
            if same_frames(first, second) =>
        {
            Some([with_next - 1, without_next - 1])
        }
        _ => None,
    }
}

/// The header of a `--prefix-search` report whose deciding event `event`,
/// #`decision`, is a timing decision: `with` and `without` are how long its
/// thread then runs with and without that event replayed. `slice_ends`, the
/// last events of those slices, is set when stack1 and stack2 show where the
/// deciding thread stops instead of the thread that runs next.
fn timing_decision_header(
    decision: usize,
    event: &SchedEvent,
    (with, without): (&Slice, &Slice),
    criteria: &str,
    continuation: MaybeTimeslice,
    slice_ends: Option<[usize; 2]>,
) -> String {
    let thread = event.dettid;
    let then = |slice: &Slice, stack: &str| match slice.next {
        Some((index, next)) if slice_ends.is_none() => {
            format!("then thread {next} runs at event #{index} ({stack})")
        }
        Some((index, next)) => format!("then thread {next} runs at event #{index}"),
        None => "and no other thread runs after it".to_owned(),
    };
    let mut header = format!(
        "The scheduling decision at event #{decision} of the target schedule decides the \
         outcome, and it is a timing decision: with or without it, the scheduler runs thread \
         {thread} there, so what decides is how long thread {thread} runs, not which thread \
         runs.\nWith event #{decision} replayed ({event}), thread {thread} runs {} events ({} \
         retired conditional branches) from event #{decision} on, {}, and the run meets the \
         target criteria ({criteria}).\nWithout it, scheduling without chaos {}, thread {thread} \
         runs {} events ({} retired conditional branches), {}, and the run does not.\n",
        with.events,
        with.branches,
        then(with, "stack1"),
        describe_continuation(continuation),
        without.events,
        without.branches,
        then(without, "stack2"),
    );
    header.push_str(&format!(
        "Replaying the first {decision} events and then scheduling without chaos \
         {} does not meet the target criteria; replaying event #{decision} too ({event}) does \
         ({criteria}).\n",
        describe_continuation(continuation),
    ));
    if let Some([with_end, without_end]) = slice_ends {
        header.push_str(&format!(
            "The thread that runs next has the same stack in both continuations (often a \
             thread just started), so stack1 and stack2 show where thread {thread} is when its \
             slice ends instead: at event #{with_end} with the event, at event #{without_end} \
             without it.\n"
        ));
    }
    header.push_str(&format!(
        "Thread {thread}'s own stack at event #{decision} is printed first (deciding_event in \
         the report file).\nThe outcome depends on what thread {thread} does before the other \
         thread runs: add synchronization that makes its timing irrelevant, or that enforces \
         the passing order.\n"
    ));
    header
}

/// What a stack-trace replay of a critical pair gave.
pub(super) struct StackReplay {
    /// It met the target criteria (it finished: [`AnalyzeOpts::replay_for_stacks`]).
    pub(super) met_target: bool,
    /// The stacks at its schedule's events `index - 1` and `index`.
    stacks: [Option<PrettyBacktrace>; 2],
    /// Where it left its schedule before passing event `index`, if it did.
    left_schedule: Option<Departure>,
    /// The threads it ran at events `index - 1` and `index`, if it
    /// recorded them.
    ran: [Option<DetTid>; 2],
    /// Its access trace, when it recorded one.
    traced: Option<TracedReplay>,
}

impl StackReplay {
    /// Whether the replay followed its schedule through event `event`, so
    /// that a stack it took there is that event's.
    fn followed_through(&self, event: usize) -> bool {
        match &self.left_schedule {
            None => true,
            Some(Departure::OtherEvent { index, .. }) => *index > event,
            Some(Departure::Ended { events }) => *events > event,
        }
    }
}

/// Where a replay left the schedule it replayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Departure {
    /// At this event it ran another event than the schedule's: another
    /// thread, operation or instruction pointer, compared as the scheduler
    /// does when it takes a stack (the count and time aside).
    OtherEvent {
        index: usize,
        expected: SchedEvent,
        ran: SchedEvent,
    },
    /// It ended after this many events.
    Ended { events: usize },
}

impl std::fmt::Display for Departure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Departure::OtherEvent {
                index,
                expected,
                ran,
            } => write!(
                f,
                "ran {ran} at event #{index}, where the schedule has {expected}"
            ),
            Departure::Ended { events } => write!(f, "ended after {events} events"),
        }
    }
}

/// Ends the analysis unless every stack-trace replay observed the outcome the
/// search observed for its schedule. Each replay is `(name, whether the
/// search's run met the target, whether the replay met it)`. A replay that
/// observed the opposite outcome cannot certify the decision, in either
/// direction, so no opposite-outcome pair is established; `inspect` names the
/// diagnostics to read.
fn require_repeated_outcomes(replays: &[(&str, bool, bool)], inspect: &str) -> anyhow::Result<()> {
    let opposite: Vec<String> = replays
        .iter()
        .filter(|(_, expected, observed)| expected != observed)
        .map(|(replay, expected, _)| {
            format!(
                "{replay} observed the opposite of the search's run, which {} the target",
                if *expected { "met" } else { "missed" }
            )
        })
        .collect();
    if opposite.is_empty() {
        return Ok(());
    }
    bail!(
        "the stack-trace replays did not repeat the search's outcomes ({}); no opposite-outcome \
         pair was established. Inspect {inspect} diagnostics and stabilize replay before \
         retrying analysis.",
        opposite.join("; ")
    )
}

/// Whether `ran` is the event `expected`, as the scheduler compares them when
/// it takes a stack: the count and the time aside, and only instruction
/// pointers present in the recorded event constrain the observed ones.
fn same_event(expected: &SchedEvent, ran: &SchedEvent) -> bool {
    expected.dettid == ran.dettid
        && expected.op == ran.op
        && (expected.start_rip.is_none() || expected.start_rip == ran.start_rip)
        && (expected.end_rip.is_none() || expected.end_rip == ran.end_rip)
}

/// The first of the first `until` events of `requested` at which `realized`
/// ran another event, or ended.
pub(super) fn departure(
    requested: &[SchedEvent],
    realized: &[SchedEvent],
    until: usize,
) -> Option<Departure> {
    let until = until.min(requested.len());
    for (index, expected) in requested[..until].iter().enumerate() {
        match realized.get(index) {
            None => return Some(Departure::Ended { events: index }),
            Some(ran) if !same_event(expected, ran) => {
                return Some(Departure::OtherEvent {
                    index,
                    expected: expected.clone(),
                    ran: ran.clone(),
                });
            }
            Some(_) => {}
        }
    }
    None
}

/// The thread a stack was taken on, as the guest numbers it (which is the
/// scheduler's numbering under Hermit's thread-id virtualization).
pub(super) fn stack_thread(stack: &PrettyBacktrace) -> Option<DetTid> {
    let thread = serde_json::to_value(stack)
        .ok()?
        .get("thread_id")?
        .as_i64()?;
    Some(DetTid::from_raw(i32::try_from(thread).ok()?))
}

/// The stacks of the two racing operations, in the passing schedule's order,
/// each with the replay it came from; `threads` are the threads of the
/// passing schedule's events `index - 1` and `index`. Those events are the
/// failing schedule's `index` and `index - 1`, so each stack can come from
/// either replay: preferably one that followed its schedule through that
/// event, else one taken on that operation's thread (the replay ran that
/// thread there, or the stack says so), said to be possibly another
/// occurrence of the operation. A stack taken on another thread is left
/// out: a replay that left its schedule can take one there.
fn merge_stacks(
    baseline: &StackReplay,
    target: &StackReplay,
    index: usize,
    threads: [DetTid; 2],
) -> [Option<(PrettyBacktrace, String)>; 2] {
    [0, 1].map(|slot| {
        let other = 1 - slot;
        let candidates = [
            ("the baseline replay", baseline, slot, index - 1 + slot),
            ("the target replay", target, other, index - 1 + other),
        ];
        candidates
            .iter()
            .find(|(_, replay, stack, event)| {
                replay.stacks[*stack].is_some() && replay.followed_through(*event)
            })
            .map(|(name, replay, stack, _)| {
                (replay.stacks[*stack].clone().unwrap(), (*name).to_owned())
            })
            .or_else(|| {
                candidates.iter().find_map(|(name, replay, stack, _)| {
                    let taken = replay.stacks[*stack].as_ref()?;
                    let on_its_thread = replay.ran[*stack] == Some(threads[slot])
                        || stack_thread(taken) == Some(threads[slot]);
                    on_its_thread.then_some(())?;
                    replay.stacks[*stack].clone().map(|stack| {
                        (
                            stack,
                            format!(
                                "{name}, which left its schedule before this operation, so the \
                                 stack may be another occurrence of it"
                            ),
                        )
                    })
                })
            })
    })
}

/// Why neither replay captured `which` (the stack at the passing schedule's
/// event `event`).
fn missing_stack_reason(
    which: &str,
    (event, target_event): (usize, usize),
    baseline: &StackReplay,
    target: &StackReplay,
) -> String {
    let describe = |replay: &StackReplay, event: usize| match &replay.left_schedule {
        Some(departure) if !replay.followed_through(event) => {
            format!("left its schedule: it {departure}")
        }
        _ => format!(
            "followed its schedule through event #{event}, but left no readable stack there"
        ),
    };
    format!(
        "{which} is not available: no stack-trace replay captured that operation (event #{event} \
         of the passing schedule). The baseline replay {}; the target replay {}. Schedule replay \
         did not reproduce these runs; check that they replay (--selfcheck) on a host with an \
         exact branch counter (hermit host-capabilities).",
        describe(baseline, event),
        describe(target, target_event),
    )
}

/// The line of `text` that holds `pattern`'s first match.
fn matched_line<'a>(pattern: &Regex, text: &'a str) -> Option<&'a str> {
    let found = pattern.find(text)?;
    let start = text[..found.start()].rfind('\n').map_or(0, |at| at + 1);
    let end = text[found.start()..]
        .find('\n')
        .map_or(text.len(), |at| found.start() + at);
    Some(&text[start..end])
}

/// Whether the replay at workspace root `replay` met the criteria with
/// another failure than the target run at root `target`: whether the line
/// each output pattern (`patterns`, by stream) matches differs between them.
/// Output the patterns do not match may differ with the interleaving and is
/// not compared.
fn changed_output(
    target: &Path,
    replay: &Path,
    patterns: [(&str, Option<&Regex>); 2],
) -> Option<String> {
    patterns.into_iter().find_map(|(stream, pattern)| {
        let pattern = pattern?;
        let read = |root: &Path| {
            std::fs::read(root.with_extension(stream))
                .ok()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        };
        let (want, got) = (read(target)?, read(replay)?);
        let (want, got) = (matched_line(pattern, &want)?, matched_line(pattern, &got)?);
        (want != got).then(|| {
            format!(
                "the final target schedule meets the target criteria with another failure than \
                 the target run: the {stream} line that --target-{stream} matches is {got:?}, \
                 where the target run's is {want:?}. The critical pair may belong to that other \
                 failure; narrow --target-{stream} to tell them apart."
            )
        })
    })
}

impl AnalyzeOpts {
    /// The branch-count difference two replays of one control schedule may
    /// show and still count as one realized trace
    /// (`schedule_search::Config::max_branch_count_jitter`): on a host whose
    /// branch counter is not exact only, which analyze says. Elsewhere the two
    /// must be identical, event times included.
    fn replay_branch_jitter(&self) -> Option<u32> {
        let reason = (self.inexact_branch_counter)()?;
        eprintln!(
            ":: {} this host's branch counter is not exact ({reason}), so two replays of one \
             schedule count as the same trace when their branch counts differ by at most {}",
            "NOTE:".yellow().bold(),
            INEXACT_COUNTER_BRANCH_JITTER
        );
        Some(INEXACT_COUNTER_BRANCH_JITTER)
    }

    /// The default search's configuration: `--verbose`, `--run-needleman`,
    /// `--jitter-dist`, and the branch-count difference two replays of one
    /// control schedule may show, on a host whose branch counter is not exact
    /// only ([`Self::replay_branch_jitter`]).
    fn bisect_config(&self) -> Config {
        let mut cfg = Config {
            verbose: self.verbose,
            needleman_search: self.run_needleman,
            max_branch_count_jitter: self.replay_branch_jitter(),
            ..Default::default()
        };
        if let Some(dist) = self.jitter_dist {
            cfg.max_jitter_editdist = dist;
            cfg.max_jitter_swapdist = dist * dist;
        }
        cfg
    }

    pub fn get_tmp(&self) -> anyhow::Result<&Path> {
        if let Some(pb) = &self.tmp_dir {
            Ok(pb.as_path())
        } else {
            bail!("Expected tmp_dir to be set at this point!")
        }
    }

    /// The chaos run of `--search` round `round`, with schedule seed
    /// `sched_seed`. The one that matches becomes the target, whose log
    /// `--selfcheck` compares.
    pub(super) fn search_run(&self, round: u64, sched_seed: u64) -> anyhow::Result<RunData> {
        let runname = format!("search_round_{:0wide$}", round, wide = 3);
        let mut rundat = RunData::new_baseline(self, runname)?
            .with_preemption_recording()
            .compared_by_selfcheck();
        rundat.runopts.det_opts.det_config.sched_seed = Some(sched_seed);
        if self.imprecise_search {
            rundat.runopts.det_opts.det_config.imprecise_timers = true; // TODO: enable this by default when bugs are fixed.
        }
        Ok(rundat)
    }

    /// Launch a chaos run searching for a target (e.g. failing) schudule.
    /// Returns Some if a target schedule is found.
    fn launch_search(&self, round: u64, sched_seed: u64) -> Result<Option<RunData>, Error> {
        yellow_msg(&format!(
            "Searching (round {}) for a target execution, chaos --sched-seed={} ",
            round, sched_seed
        ));
        let mut rundat = self.search_run(round, sched_seed)?;
        rundat.launch()?;
        if rundat.is_a_match() {
            eprintln!(
                ":: {}:\n    {}",
                "Target run established by --search. Reproducer"
                    .green()
                    .bold(),
                rundat.to_repro(),
            );
            Ok(Some(rundat))
        } else {
            Ok(None)
        }
    }

    /// `run` replaying the target's preemption record at `path`: one
    /// minimization edited when `--minimize` ran, which replays as edited
    /// ([`RunData::with_edited_preempts_path_in`]); otherwise the target
    /// run's recording, which replays strictly.
    fn replaying_the_target_record(&self, run: RunData, path: PathBuf) -> RunData {
        if self.minimize {
            run.with_edited_preempts_path_in(path)
        } else {
            run.with_preempts_path_in(path)
        }
    }

    /// The run that replays the preemptions in `preempts_path`, as a
    /// `--minimize` round does.
    pub(super) fn preempts_replay_run(
        &self,
        runname: &str,
        preempts_path: &Path,
    ) -> anyhow::Result<RunData> {
        Ok(RunData::new_baseline(self, runname.to_string())?
            .with_edited_preempts_path_in(preempts_path.to_path_buf())
            .compared_by_selfcheck())
    }

    // TODO: REMOVE. Only used by minimize atm.
    //
    /// Launch a run with preempts provided (to replay). Return true if it matches the
    /// criteria. If provided, additionally record full schedule events from the run to
    /// `record_sched_path`. The last of these runs to match is the minimized target, whose log
    /// --selfcheck compares.
    pub(super) fn launch_from_preempts_to_sched(
        &self,
        runname: &str,
        preempts_path: &Path,
        record_sched_path: Option<&Path>,
    ) -> anyhow::Result<(bool, RunOpts)> {
        let mut run = self.preempts_replay_run(runname, preempts_path)?;
        if let Some(path) = record_sched_path {
            run = run.with_schedule_recording_to(path.to_path_buf());
        }
        run.launch()?;
        let is_match = run.is_a_match();
        Ok((is_match, run.into_runopts()))
    }

    /// Replay `schedule` (written at `schedule_path`) for the stacks of the
    /// critical pair, its events `index - 1` and `index`, recording the
    /// schedule the replay realized. A replay that does not finish ends the
    /// analysis with its error (`incomplete_trial`): its stacks stay in the
    /// workspace, but only a finished replay's are used.
    pub(super) fn replay_for_stacks(
        &self,
        runname: &str,
        schedule_path: &Path,
        schedule: &[SchedEvent],
        index: usize,
        trace: Option<(&'static str, u64)>,
        launch: impl FnOnce(&mut RunData) -> anyhow::Result<()>,
    ) -> anyhow::Result<StackReplay> {
        let run = RunData::new_baseline(self, runname.to_string())?
            .with_schedule_replay_from(schedule_path.to_path_buf())
            .with_schedule_recording();
        let (role, from) = trace.unzip();
        let (mut run, request) = self.request_trace(run, role.unwrap_or_default(), from);
        let root_path = run.root_path();
        let realized = run.sched_path_out().to_path_buf();
        let paths = [
            root_path.with_extension("stack1"),
            root_path.with_extension("stack2"),
        ];
        run.runopts.det_opts.det_config.stacktrace_event = vec![
            (index as u64 - 1, Some(paths[0].clone())),
            (index as u64, Some(paths[1].clone())),
        ];
        launch(&mut run).map_err(|error| incomplete_trial(error, &root_path))?;
        eprintln!(
            "\n:: {}\n{}",
            "Stack-trace replay finished.  Repro command:"
                .green()
                .bold(),
            run.to_repro()
        );
        let mut stacks = [None, None];
        for (stack, path) in stacks.iter_mut().zip(&paths) {
            let Ok(file) = File::open(path) else {
                continue;
            };
            match serde_json::from_reader(file) {
                Ok(parsed) => *stack = Some(parsed),
                Err(error) => eprintln!(
                    ":: {} cannot read the stack trace in {} ({error}); it is left out",
                    "WARNING:".yellow().bold(),
                    path.display()
                ),
            }
        }
        let realized_path = realized;
        let realized = PreemptionReader::try_new(&realized_path)
            .with_context(|| {
                format!(
                    "completed stack-trace replay {runname} has no readable recorded schedule at \
                     {}; retain the trial diagnostics and retry recording before analysis",
                    realized_path.display()
                )
            })?
            .into_inner()
            .into_global();
        let ran_at = |event: usize| realized.get(event).map(|event| event.dettid);
        let left_schedule = departure(schedule, &realized, index + 1);
        let ran = [ran_at(index - 1), ran_at(index)];
        let traced = request
            .map(|request| request.ran_with(left_schedule.clone(), realized, &realized_path));
        Ok(StackReplay {
            met_target: run.is_a_match(),
            stacks,
            left_schedule,
            ran,
            traced,
        })
    }

    /// One `--prefix-search` trial: replay the first `len` events of `target`,
    /// then let the scheduler go on without chaos, with timeslices of
    /// `continuation`. The trial's record keeps the callback checkpoints
    /// within the prefix ([`PreemptionRecord::replayed_prefix`]), so its
    /// slices end where the recording's did, all but the one a checkpoint
    /// ended at the prefix's end: where that slice ends decides what runs
    /// next, which is event `len`'s decision. A trial that replayed it
    /// would already make that decision, and the search would name the
    /// event before it, with the thread that ran up to it on both sides of
    /// the pair. A lone end taken without a stop isn't such a decision,
    /// since no other thread could run, and the record keeps it even last:
    /// without it the continuation's timeslice would decide that event's
    /// count, and the trial would depart inside its own prefix. It also keeps
    /// the background starts the prefix reaches and the recording's format,
    /// with the lone-slice ends taken without a stop that only that format
    /// holds; stated in the trials' shared format below it, a record whose
    /// lone thread reached its own check-in from such an end is refused.
    fn prefix_trial(
        &self,
        runname: &str,
        target: &PreemptionRecord,
        len: usize,
        continuation: MaybeTimeslice,
    ) -> anyhow::Result<RunData> {
        let mut run = RunData::new_baseline(self, runname.to_string())?;
        run.runopts
            .set_analysis_continuation_timeslice(continuation);
        let path = run.sched_path_in().to_path_buf();
        // This is an edited prefix plus a new continuation, not a full replay
        // under the target's drawn maximum. Keep the generated record and
        // the trial's explicit maximum consistent, without changing target.
        let prefix = target
            .replayed_prefix(len)
            .with_chaos_timeslice(continuation.map(NonZeroU64::get));
        self.write_trial_record(prefix, &path)?;
        Ok(run.with_schedule_replay_from(path))
    }

    /// Launch a prefix trial; true when its completed outcome meets the target.
    fn launch_prefix_trial(
        &self,
        run: &mut RunData,
        launch: impl FnOnce(&mut RunData) -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        if self.verbose {
            eprintln!(
                ":: {}\n    {}",
                "Prefix trial, repro command:".yellow().bold(),
                run.to_repro()
            );
        }
        launch(run).map_err(|error| incomplete_trial(error, &run.root_path()))?;
        Ok(run.is_a_match())
    }

    /// `--prefix-search`: find the shortest prefix of the target schedule that,
    /// replayed and then continued without chaos, still meets the target
    /// criteria. Returns the index of that prefix's last event. A trial
    /// counts only if its replay followed its prefix
    /// (`refuse_a_departed_prefix_trial`).
    pub fn phase5_prefix_search(
        &self,
        target_record: &PreemptionRecord,
    ) -> anyhow::Result<PrefixDecision> {
        self.phase5_prefix_search_with(target_record, |trial, len, continuation| {
            let mut run = self.prefix_trial(
                &format!("prefix_round_{trial:03}"),
                target_record,
                len,
                continuation,
            )?;
            let met = self.launch_prefix_trial(&mut run, RunData::launch)?;
            refuse_a_departed_prefix_trial(&run, len)?;
            Ok(met)
        })
    }

    fn phase5_prefix_search_with(
        &self,
        target_record: &PreemptionRecord,
        mut launch: impl FnMut(usize, usize, MaybeTimeslice) -> anyhow::Result<bool>,
    ) -> anyhow::Result<PrefixDecision> {
        let target = target_record.schedevents();
        self.progress.phase(Phase::PrefixSearch);
        let mut trial = 0;
        // How each prefix's last trial ended, per continuation, and the run
        // that was.
        let mut ends = Ends::new();
        let mut runs = BTreeMap::new();
        let mut meets_target = |len: usize, continuation: MaybeTimeslice| -> anyhow::Result<bool> {
            trial += 1;
            let is_match = launch(trial, len, continuation)?;
            eprintln!(
                ":: Prefix of {len} of {} events => {}",
                target.len(),
                if is_match {
                    format!("target condition ({})", self.display_criteria())
                } else {
                    "baseline condition".to_string()
                }
            );
            let end = if is_match {
                TrialEnd::Met
            } else {
                TrialEnd::Missed
            };
            ends.insert((len, continuation), end);
            runs.insert((len, continuation), format!("prefix_round_{trial:03}"));
            self.progress
                .bracket(prefix_bracket(&ends, &runs, continuation, target.len()));
            Ok(is_match)
        };

        let run_timeslice = target_record
            .chaos_timeslice()
            .and_then(NonZeroU64::new)
            .or(self.trial_max_timeslice()?);
        self.refuse_unsound_continuation_for(run_timeslice)?;
        let candidates = match self.continuation_timeslice {
            ContinuationTimeslice::Auto => continuation_candidates(run_timeslice),
            ContinuationTimeslice::Nanos(nanos) => vec![Some(nanos)],
        };
        let continuation = choose_continuation(&candidates, target.len(), &mut meets_target)?;
        eprintln!(
            ":: Searching the prefixes continued without chaos {}",
            describe_continuation(continuation)
        );
        let mut meets_target = |len| meets_target(len, continuation);
        let passing = search_prefix_boundary(target.len(), &mut meets_target)?;
        let failing = passing + 1;
        // On a host whose branch counter is not exact, two replays of one
        // prefix can differ, so the boundary is checked once more.
        if meets_target(passing)? || !meets_target(failing)? {
            bail!(
                "prefix boundary did not reproduce opposite outcomes for {passing} and \
                 {failing} events; no deciding event was established. Inspect the prefix trial \
                 diagnostics and stabilize replay before retrying analysis."
            );
        }
        eprintln!(
            ":: The scheduling decision at event #{passing} of {} decides the outcome: {}",
            target.len(),
            target[passing]
        );
        Ok(PrefixDecision {
            schedule: target_record.clone(),
            decision: passing,
            continuation,
        })
    }

    /// Replay the first `len` events of `schedule` as a prefix trial and
    /// return whether it met the target with the stack at schedule position
    /// `position`: a replayed event, or, at `len`, the first event the
    /// scheduler ran after the prefix.
    ///
    /// The stack is requested by schedule position
    /// (`--stacktrace-at-schedule-positions`), not by traced index: the trial
    /// can observe events its schedule does not hold before `position`, such
    /// as a polling retry the recording did not make, and a traced index
    /// would then name a neighbouring event
    /// (https://github.com/rrnewton/hermit/issues/4917).
    fn prefix_stack(
        &self,
        runname: &str,
        schedule: &PreemptionRecord,
        len: usize,
        position: usize,
        continuation: MaybeTimeslice,
    ) -> anyhow::Result<(bool, Option<PrettyBacktrace>)> {
        let (is_match, stack, _) =
            self.traced_prefix_stack(runname, schedule, len, position, continuation, None)?;
        Ok((is_match, stack))
    }

    /// [`Self::prefix_stack`] for the target side of the report: with
    /// `trace_from` set, the trial also records its schedule and an access
    /// trace from that event.
    fn traced_prefix_stack(
        &self,
        runname: &str,
        schedule: &PreemptionRecord,
        len: usize,
        position: usize,
        continuation: MaybeTimeslice,
        trace_from: Option<u64>,
    ) -> anyhow::Result<(bool, Option<PrettyBacktrace>, Option<TracedReplay>)> {
        let (run, stack_path) =
            self.prefix_stack_trial(runname, schedule, len, position, continuation)?;
        let (mut run, request) = self.request_trace(run, "target", trace_from);
        let is_match = self.launch_prefix_trial(&mut run, RunData::launch)?;
        eprintln!(
            ":: {}\n{}",
            "Stack-trace run completed.  Repro command:".green().bold(),
            run.to_repro()
        );
        let stack = match File::open(&stack_path) {
            Ok(file) => Some(serde_json::from_reader(file).with_context(|| {
                format!("cannot parse the stack trace in {}", stack_path.display())
            })?),
            Err(_) => None,
        };
        let traced = request.map(|request| {
            let realized = run.sched_path_out().to_path_buf();
            request.ran(schedule.schedevents(), &realized, len)
        });
        Ok((is_match, stack, traced))
    }

    /// The prefix trial `prefix_stack` launches, and the file its stack goes
    /// to: the stack at schedule `position`, requested by position.
    fn prefix_stack_trial(
        &self,
        runname: &str,
        schedule: &PreemptionRecord,
        len: usize,
        position: usize,
        continuation: MaybeTimeslice,
    ) -> anyhow::Result<(RunData, PathBuf)> {
        let mut run = self.prefix_trial(runname, schedule, len, continuation)?;
        let stack_path = run.root_path().with_extension("stack");
        let config = &mut run.runopts.det_opts.det_config;
        config.stacktrace_event = vec![(position as u64, Some(stack_path.clone()))];
        config.stacktrace_at_schedule_positions = true;
        Ok((run, stack_path))
    }

    /// The completed outcome and schedule of a prefix trial: the replayed
    /// events, then the events the scheduler ran after them, and the file the
    /// schedule is recorded in.
    fn prefix_continuation(
        &self,
        runname: &str,
        schedule: &PreemptionRecord,
        len: usize,
        continuation: MaybeTimeslice,
        trace: Option<(&'static str, u64)>,
        launch: impl FnOnce(&mut RunData) -> anyhow::Result<bool>,
    ) -> anyhow::Result<(CompletedScheduleTrial, PathBuf, Option<TracedReplay>)> {
        let run = self
            .prefix_trial(runname, schedule, len, continuation)?
            .with_schedule_recording();
        let (role, from) = trace.unzip();
        let (mut run, request) = self.request_trace(run, role.unwrap_or_default(), from);
        let path = run.sched_path_out().to_path_buf();
        let target_met = launch(&mut run)?;
        let record = PreemptionReader::try_new(&path).with_context(|| {
            format!(
                "completed prefix trial has no readable recorded schedule at {}; \
                 retain the trial diagnostics and retry recording before analysis",
                path.display()
            )
        })?;
        let record = record.into_inner();
        RunData::require_complete_record(&record, &path)?;
        let traced = request.map(|request| request.ran(schedule.schedevents(), &path, len));
        Ok((
            CompletedScheduleTrial {
                target_met,
                schedule: record.into_global(),
            },
            path,
            traced,
        ))
    }

    /// The report's "Racing accesses" section for a prefix decision at
    /// `decision`: `target` replayed the first `len` events of `schedule` and
    /// `baseline` one fewer, both then continuing at `continuation`. The
    /// stacks come from a replay of the target's continuation. `None` when a
    /// side recorded no trace (`--no-racing-accesses`). `target_met`: whether
    /// the target replay met the target.
    fn prefix_racing_accesses(
        &self,
        decision: usize,
        (schedule, len, continuation): (&PreemptionRecord, usize, MaybeTimeslice),
        target: Option<TracedReplay>,
        baseline: Option<TracedReplay>,
        target_met: bool,
    ) -> Option<RacingAccesses> {
        let (target, baseline) = (target?, baseline?);
        // `continued_record` refuses a record whose callback checkpoints do
        // not attach to its events (UNATTACHED_CHECKPOINTS): a replay then
        // fails with that refusal, never replaying a bare schedule.
        let record = continued_record(schedule, len, &target.realized, &target.realized_path)
            .map_err(|error| format!("{error:#}"));
        // Where each run recorded the schedule a candidate's check edits.
        let realized = [
            ("target", target.realized_path.clone()),
            ("baseline", baseline.realized_path.clone()),
        ];
        let racing = self.racing_accesses(
            decision,
            target,
            baseline,
            target_met,
            |runname| {
                let record = record
                    .as_ref()
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                self.prefix_trial(runname, record, record.schedevents().len(), continuation)
            },
            // A candidate's check replays a schedule of the run it checks
            // under the callback checkpoints of that run's prefix, up to where
            // the edit starts, then continues as the search's trials did.
            |runname, role, edited, unchanged, replay| {
                let edited_from = realized
                    .iter()
                    .find_map(|(side, path)| (*side == role).then_some(path.as_path()))
                    .unwrap_or_else(|| Path::new(runname));
                let edited = continued_record(
                    schedule,
                    check_prefix_len(len, role, unchanged),
                    edited,
                    edited_from,
                )?;
                self.prefix_trial(runname, &edited, replay, continuation)
            },
        );
        Some(racing)
    }

    /// The report of `--prefix-search`: the stacks of the two threads that
    /// could run at the deciding event.
    pub fn phase6_record_prefix_outputs(&self, found: PrefixDecision) -> anyhow::Result<Report> {
        let timeslice = found.continuation;
        self.phase6_record_prefix_outputs_with(
            found,
            |runname, schedule, len, position, trace_from| {
                self.traced_prefix_stack(runname, schedule, len, position, timeslice, trace_from)
            },
            |schedule, len, trace| {
                self.prefix_continuation(
                    "final_baseline_schedule",
                    schedule,
                    len,
                    timeslice,
                    trace,
                    |run| self.launch_prefix_trial(run, RunData::launch),
                )
            },
        )
    }

    fn phase6_record_prefix_outputs_with<S, C>(
        &self,
        found: PrefixDecision,
        mut stack: S,
        continuation: C,
    ) -> anyhow::Result<Report>
    where
        S: FnMut(
            &str,
            &PreemptionRecord,
            usize,
            usize,
            Option<u64>,
        ) -> anyhow::Result<(bool, Option<PrettyBacktrace>, Option<TracedReplay>)>,
        C: FnOnce(
            &PreemptionRecord,
            usize,
            Option<(&'static str, u64)>,
        )
            -> anyhow::Result<(CompletedScheduleTrial, PathBuf, Option<TracedReplay>)>,
    {
        let PrefixDecision {
            schedule,
            decision,
            continuation: timeslice,
        } = found;
        self.progress.phase(Phase::StackTraces);
        let trace_from = self.race_trace_from(decision);
        let (target_met, chosen, target_trace) = stack(
            "final_target_for_stacktraces",
            &schedule,
            decision + 1,
            decision,
            trace_from,
        )?;
        if !target_met {
            bail!(
                "final target prefix replay did not meet the target criteria; no opposite-outcome \
                 pair was established. Inspect final_target_for_stacktraces diagnostics and \
                 stabilize replay before retrying analysis."
            );
        }
        // The thread the scheduler runs at event #decision once the prefix
        // ends. A stack is requested by a position of the replayed schedule,
        // so the prefix trial without event #decision runs first with its
        // schedule recorded, and the stack is taken from a replay of that
        // schedule's first decision + 1 events.
        let (completed, continued_path, mut baseline_trace) = continuation(
            &schedule,
            decision,
            trace_from.map(|from| ("baseline", from)),
        )?;
        if completed.target_met {
            bail!(
                "final baseline prefix continuation met the target criteria; no opposite-outcome \
                 pair was established. Inspect final_baseline_schedule diagnostics and stabilize \
                 replay before retrying analysis."
            );
        }
        let continued = completed.schedule;
        if continued
            .get(decision)
            .is_some_and(|event| event.dettid == schedule.schedevents()[decision].dettid)
            && let Some(report) = self.report_timing_decision(
                &schedule,
                decision,
                timeslice,
                (target_met, &chosen),
                (&continued, &continued_path, &mut baseline_trace),
            )?
        {
            return Ok(report);
        }
        let instead = if continued.len() > decision {
            let baseline = continued_record(&schedule, decision, &continued, &continued_path)?;
            let (baseline_met, instead, _) = stack(
                "final_baseline_for_stacktraces",
                &baseline,
                decision + 1,
                decision,
                None,
            )?;
            if baseline_met {
                bail!(
                    "final baseline stack replay met the target criteria; no opposite-outcome \
                     pair was established. Inspect final_baseline_for_stacktraces diagnostics \
                     and stabilize replay before retrying analysis."
                );
            }
            instead
        } else {
            eprintln!(
                ":: {} the run without event #{decision} ended after {} events, so no thread \
                 runs there instead and stack2 is empty",
                "WARNING:".yellow().bold(),
                continued.len()
            );
            None
        };

        let racing_accesses = self.prefix_racing_accesses(
            decision,
            (&schedule, decision + 1, timeslice),
            target_trace,
            baseline_trace,
            target_met,
        );

        let report = self.prefix_report(
            schedule.schedevents(),
            decision,
            &continued,
            ([chosen, instead], racing_accesses),
            timeslice,
        );
        println!("{}", prefix_report_banner(&report));
        println!("{}", report.header);
        Self::print_stack(
            "stack1",
            report
                .critical_event1
                .as_ref()
                .map_or(&None, |event| &event.stack),
        );
        Self::print_stack(
            "stack2",
            report
                .critical_event2
                .as_ref()
                .map_or(&None, |event| &event.stack),
        );
        Self::print_racing_accesses(&report.racing_accesses);
        println!("\n{}", report.additional_context);
        Ok(report)
    }

    /// Assemble the prefix report from the search and stack-trace results.
    fn prefix_report(
        &self,
        schedule: &[SchedEvent],
        decision: usize,
        continued: &[SchedEvent],
        ([chosen, instead], racing_accesses): (
            [Option<PrettyBacktrace>; 2],
            Option<RacingAccesses>,
        ),
        continuation: MaybeTimeslice,
    ) -> Report {
        let mut header = format!(
            "The scheduling decision at event #{decision} of the target schedule decides the \
             outcome.\nReplaying the first {decision} events and then scheduling without chaos \
             {} does not meet the target criteria; replaying event #{decision} too ({}) does \
             ({}).\n",
            describe_continuation(continuation),
            schedule[decision],
            self.display_criteria()
        );
        header.push_str(&stack_pair_sentences(
            schedule[decision].dettid,
            continued.get(decision).map(|event| event.dettid),
        ));
        let context = Self::generate_context(schedule, decision.max(1), self.execution_context);

        Report {
            verdict: Verdict::CriticalEvents,
            verdict_reason: None,
            header,
            additional_context: context,
            baseline_run: false,
            critical_event1: Some(ReportCriticalEvent {
                event_index: decision,
                stack: chosen,
            }),
            critical_event2: Some(ReportCriticalEvent {
                event_index: decision,
                stack: instead,
            }),
            branch_counter_warning: self.branch_counter_warning.clone(),
            deciding_event: None,
            racing_accesses,
            partial: None,
        }
    }

    /// The report of `--prefix-search` when the scheduler runs the same
    /// thread at the deciding event without it (`continued`, recorded at
    /// `continued_path`, is the schedule without it) as the target schedule
    /// does: the decision is how long that thread runs, so the report shows
    /// the thread that runs next in each continuation, and the deciding
    /// thread's own stack (`deciding`, from a trial that met the target or
    /// not) separately. `None` when the continuation with the event does not
    /// bear that out (it does not run the thread there, or the thread runs
    /// exactly as long in both): the usual report follows.
    fn report_timing_decision(
        &self,
        schedule: &PreemptionRecord,
        decision: usize,
        continuation: MaybeTimeslice,
        deciding: (bool, &Option<PrettyBacktrace>),
        without_event: (&[SchedEvent], &Path, &mut Option<TracedReplay>),
    ) -> anyhow::Result<Option<Report>> {
        self.report_timing_decision_with(
            schedule,
            decision,
            continuation,
            deciding,
            without_event,
            (
                |record, len| {
                    self.prefix_continuation(
                        "final_target_schedule",
                        record,
                        len,
                        continuation,
                        self.race_trace_from(decision).map(|from| ("target", from)),
                        |run| self.launch_prefix_trial(run, RunData::launch),
                    )
                },
                |runname, variant, len, position| {
                    self.prefix_stack(runname, variant, len, position, continuation)
                },
            ),
        )
    }

    /// [`Self::report_timing_decision`], with `continue_target` running the
    /// continuation of a record's first `len` events and `stack` each
    /// stack-trace replay (its name, record, length and the event to take
    /// the stack at), both giving completed outcomes or ending the analysis.
    fn report_timing_decision_with<CT, S>(
        &self,
        schedule: &PreemptionRecord,
        decision: usize,
        continuation: MaybeTimeslice,
        (target_met, deciding): (bool, &Option<PrettyBacktrace>),
        (continued, continued_path, baseline_trace): (
            &[SchedEvent],
            &Path,
            &mut Option<TracedReplay>,
        ),
        (continue_target, stack): (CT, S),
    ) -> anyhow::Result<Option<Report>>
    where
        CT: FnOnce(
            &PreemptionRecord,
            usize,
        )
            -> anyhow::Result<(CompletedScheduleTrial, PathBuf, Option<TracedReplay>)>,
        S: Fn(
            &str,
            &PreemptionRecord,
            usize,
            usize,
        ) -> anyhow::Result<(bool, Option<PrettyBacktrace>)>,
    {
        let events = schedule.schedevents();
        let thread = events[decision].dettid;
        let (target_completed, target_continued_path, target_trace) =
            continue_target(schedule, decision + 1)?;
        if !target_completed.target_met {
            bail!(
                "final target prefix continuation did not meet the target criteria; no \
                 opposite-outcome pair was established. Inspect final_target_schedule diagnostics \
                 and stabilize replay before retrying analysis."
            );
        }
        let target_continued = target_completed.schedule;
        let with = slice_from(&target_continued, decision, thread);
        let without = slice_from(continued, decision, thread);
        if with.events == 0 || (with.events, with.branches) == (without.events, without.branches) {
            eprintln!(
                ":: {} without event #{decision} the scheduler runs thread {thread} there too, \
                 but the run with it {}; reporting the two threads at that event instead",
                "WARNING:".yellow().bold(),
                if with.events == 0 {
                    "does not run it there (its continuation was not recorded, or left the \
                     schedule)"
                } else {
                    "runs it for exactly as long"
                }
            );
            return Ok(None);
        }
        // Each continuation replays under the checkpoints of the prefix it
        // continued; one they do not attach to ends the analysis before any
        // stack-trace replay.
        let with_record = continued_record(
            schedule,
            decision + 1,
            &target_continued,
            &target_continued_path,
        )?;
        let without_record = continued_record(schedule, decision, continued, continued_path)?;
        let next_stack = |runname: &str, variant: &PreemptionRecord, slice: &Slice| match slice.next
        {
            Some((index, _)) => stack(runname, variant, index + 1, index),
            None => Ok((false, None)),
        };
        let (next_target_met, stack1) =
            next_stack("final_target_next_for_stacktraces", &with_record, &with)?;
        let (baseline_met, stack2) = next_stack(
            "final_baseline_next_for_stacktraces",
            &without_record,
            &without,
        )?;
        let mut replays = vec![
            ("final_target_for_stacktraces", true, target_met),
            ("final_baseline_next_for_stacktraces", false, baseline_met),
        ];
        if with.next.is_some() {
            replays.push(("final_target_next_for_stacktraces", true, next_target_met));
        }
        require_repeated_outcomes(
            &replays,
            "final_target_next_for_stacktraces and final_baseline_next_for_stacktraces",
        )?;
        let next_index = |variant: &[SchedEvent], slice: &Slice| {
            slice.next.map_or(variant.len(), |(index, _)| index)
        };
        let mut critical = [
            (next_index(&target_continued, &with), stack1),
            (next_index(continued, &without), stack2),
        ];
        // When the threads that run next have the same stack in both
        // continuations, those stacks tell nothing apart; where the deciding
        // thread stops does. Its stacks replace them only when both were
        // captured.
        let mut slice_ends = slice_end_events(
            &with,
            &without,
            [critical[0].1.as_ref(), critical[1].1.as_ref()],
        );
        if let Some(ends) = slice_ends {
            let stack_at = |runname: &str,
                            variant: &PreemptionRecord,
                            end: usize,
                            expected: bool|
             -> anyhow::Result<Option<PrettyBacktrace>> {
                // Even a one-event slice has this continuation's endpoint:
                // its operation batch can differ from the target event's,
                // including after a soft count mismatch in the target
                // continuation itself. Capture it from its own record and
                // check the outcome even when no stack was captured.
                let (observed, captured) = stack(runname, variant, end + 1, end)?;
                require_repeated_outcomes(&[(runname, expected, observed)], runname)?;
                Ok(captured)
            };
            let with_end = stack_at(
                "final_target_slice_end_for_stacktraces",
                &with_record,
                ends[0],
                true,
            )?;
            let without_end = stack_at(
                "final_baseline_slice_end_for_stacktraces",
                &without_record,
                ends[1],
                false,
            )?;
            match (with_end, without_end) {
                (Some(with_end), Some(without_end)) => {
                    critical = [(ends[0], Some(with_end)), (ends[1], Some(without_end))];
                }
                _ => slice_ends = None,
            }
        }
        let [(event1, stack1), (event2, stack2)] = critical;
        let mut header = timing_decision_header(
            decision,
            &events[decision],
            (&with, &without),
            &self.display_criteria(),
            continuation,
            slice_ends,
        );
        if slice_ends.is_some()
            && let (Some(first), Some(second)) = (&stack1, &stack2)
            && same_frames(first, second)
        {
            header.push_str(&format!(
                "Thread {thread} has the same stack at both events: what differs is how far it \
                 gets before the other thread runs, not where it stops.\n"
            ));
        }
        let name = |path: &Path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        header.push_str(&continuation_files_sentence(
            decision,
            &name(&target_continued_path),
            &name(continued_path),
            self.workspace_retention(),
        ));
        let context = format!(
            "With event #{decision} replayed:\n{}\nWithout it:\n{}",
            Self::generate_context(
                &target_continued,
                with.next.map_or(decision.max(1), |(index, _)| index),
                self.execution_context
            ),
            Self::generate_context(
                continued,
                without.next.map_or(decision.max(1), |(index, _)| index),
                self.execution_context
            ),
        );

        println!(
            "\n------------------------------ hermit analyze report ------------------------------"
        );
        if let Some(warning) = &self.branch_counter_warning {
            println!("{warning}");
        }
        println!("{}", header);
        // `target_met` is the stack-trace replay's (final_target_for_stacktraces)
        // while `target_trace` is final_target_schedule's, above: both replay the
        // same first `decision + 1` events of `schedule` and continue at
        // `continuation`, so they agree on whether the target is met.
        let racing_accesses = self.prefix_racing_accesses(
            decision,
            (schedule, decision + 1, continuation),
            target_trace,
            baseline_trace.take(),
            target_met,
        );
        println!("Thread {thread} at the deciding event #{decision}:");
        Self::print_stack("the deciding thread's stack", deciding);
        Self::print_stack("stack1", &stack1);
        Self::print_stack("stack2", &stack2);
        Self::print_racing_accesses(&racing_accesses);
        println!("\n{}", context);

        Ok(Some(Report {
            verdict: Verdict::CriticalEvents,
            verdict_reason: None,
            header,
            additional_context: context,
            baseline_run: false,
            critical_event1: Some(ReportCriticalEvent {
                event_index: event1,
                stack: stack1,
            }),
            critical_event2: Some(ReportCriticalEvent {
                event_index: event2,
                stack: stack2,
            }),
            branch_counter_warning: self.branch_counter_warning.clone(),
            deciding_event: Some(ReportCriticalEvent {
                event_index: decision,
                stack: deciding.clone(),
            }),
            racing_accesses,
            partial: None,
        }))
    }

    /// It's weird if no filter is specified.
    fn has_filters(&self) -> bool {
        self.target_stdout.is_some()
            || self.target_stderr.is_some()
            || self.target_exit_code != ExitStatusConstraint::Any
    }

    /// Is the criteria the most common setting of target = failure = nonzero exit.
    fn is_vanilla_criteria(&self) -> bool {
        self.target_stdout.is_none()
            && self.target_stderr.is_none()
            && self.target_exit_code == ExitStatusConstraint::NonZero
    }

    /// Write analyze's final on-target and baseline schedules, stamped
    /// ([`Self::stamp_trial_record`]) and with the callback checkpoints of
    /// the part each shares with one of `sources`, the search's endpoint
    /// records ([`trial_record_from`](crate::analyze::rundata::trial_record_from)), and say where.
    pub fn write_final_schedules(
        &self,
        failing: Vec<SchedEvent>,
        failing_path: &Path,
        passing: Vec<SchedEvent>,
        passing_path: &Path,
        sources: &[&PreemptionRecord],
    ) {
        self.write_trial_schedule_from(failing, sources, failing_path)
            .unwrap();
        eprintln!(
            "Wrote final on-target ({}) schedule to {}",
            self.display_criteria(),
            failing_path.display()
        );
        self.write_trial_schedule_from(passing, sources, passing_path)
            .unwrap();
        eprintln!(
            "Wrote final baseline (off-target) schedule to {}",
            passing_path.display()
        );
    }

    fn display_criteria(&self) -> String {
        let mut strs: Vec<String> = Vec::new();
        match &self.target_exit_code {
            ExitStatusConstraint::Exact(c) => {
                strs.push(format!("exit code={}", c));
            }
            ExitStatusConstraint::NonZero => {
                strs.push("nonzero exit".to_string());
            }
            ExitStatusConstraint::Any => {}
        }
        if self.target_stdout.is_some() {
            strs.push("matching stdout".to_string());
        }
        if self.target_stderr.is_some() {
            strs.push("matching stderr".to_string());
        }
        strs.join(", ")
    }

    /// Create the workspace in `--tmp-dir` and make it `tmp_dir`, where every
    /// run puts its files. The returned guard removes or keeps it, as
    /// `retention` says, when it is dropped.
    fn phase0_initialize(&mut self, retention: Retention) -> anyhow::Result<Workspace> {
        let workspace = Workspace::create(self.tmp_dir.as_deref(), retention)?;
        // Trials name the workspace by its canonical path, so that a relative
        // --tmp-dir, or one through a symlink, names the same directory inside
        // their container, where only a workspace under host /tmp is bound.
        let tmpdir_path = std::fs::canonicalize(workspace.path()).with_context(|| {
            format!(
                "cannot resolve the workspace {}",
                workspace.path().display()
            )
        })?;
        eprintln!(
            ":: Temp workspace: {}{}",
            tmpdir_path.display(),
            match retention {
                Retention::Remove => " (removed when analyze exits; --keep-tmp keeps it)",
                Retention::Keep { .. } => "",
            }
        );
        self.tmp_dir = Some(tmpdir_path);
        Ok(workspace)
    }

    /// Write the analysis's checkpoint into the new workspace and open its
    /// journal and progress there (`checkpoint`). Without --analyze-seed,
    /// the seed of analyze's own random choices is drawn here, once, and
    /// recorded, so that a resume makes the same choices.
    fn start_checkpoint(&mut self) -> anyhow::Result<()> {
        if self.analyze_seed.is_none() {
            self.analyze_seed = Some(rand::random());
            self.analyze_seed_drawn = true;
        }
        let workspace = self.get_tmp()?.to_path_buf();
        Checkpoint {
            version: CHECKPOINT_VERSION,
            hermit_version: crate::app::version::Version::get().to_owned(),
            identity: self.identity()?,
        }
        .write(&workspace)?;
        self.journal = Journal::open(&workspace)?;
        self.progress.write_into(&workspace);
        Ok(())
    }

    /// `--resume`: adopt the workspace `resumed` and its journal, after
    /// checking that this invocation analyzes what the recorded one did. A
    /// difference refuses (exit 122) and names each one.
    fn phase0_resume(&mut self, resumed: &Path) -> anyhow::Result<Workspace> {
        let refuse = |message: String| {
            anyhow::Error::new(crate::app::container::PolicyRefusal).context(message)
        };
        let checkpoint = Checkpoint::read(resumed).map_err(|error| {
            refuse(format!(
                "{error:#}. To analyze anyway, run the same command without --resume: that \
                 starts a new analysis (in a new workspace)."
            ))
        })?;
        let recorded = &checkpoint.identity;
        if self.analyze_seed.is_none() {
            self.analyze_seed = Some(recorded.analyze_seed);
        }
        let now = self.identity()?;
        let differences = recorded.differences(&now);
        if !differences.is_empty() {
            return Err(refuse(format!(
                "hermit analyze cannot resume the analysis in {}: it was of something else, so the \
                 outcomes its journal records do not apply. What differs:\n  - {}\nTo continue \
                 anyway, run the same command without --resume: that starts a new analysis (in a \
                 new workspace) and leaves this one as it is.",
                resumed.display(),
                differences.join("\n  - ")
            )));
        }
        let workspace = Workspace::adopt(resumed, self.workspace_retention())?;
        self.tmp_dir = Some(workspace.path().to_path_buf());
        self.journal = Journal::open(workspace.path())?;
        self.resumed_progress = Progress::read(workspace.path());
        if let Some(earlier) = &self.resumed_progress {
            self.progress.carry(earlier);
        }
        self.progress.write_into(workspace.path());
        eprintln!(
            ":: Resuming the analysis in {} (started by {}): {} runs are journaled, and each \
             takes its recorded outcome instead of running again.",
            workspace.path().display(),
            checkpoint.hermit_version,
            self.journal.len()
        );
        Ok(workspace)
    }

    /// Why the workspace stays, whatever its retention says, after the
    /// analysis ended with `result`: a partial report gave the command that
    /// continues it, or a resumed analysis did not finish, and its adopted
    /// workspace holds an earlier invocation's journaled runs.
    fn keep_workspace_because(&self, result: &anyhow::Result<ExitStatus>) -> Option<&'static str> {
        if self.partial_report_written {
            Some("a budget ended the analysis; --resume continues it, as the report above says")
        } else if self.resume.is_some() && result.is_err() {
            Some(
                "a resumed analysis that does not finish keeps its workspace and journal; \
                 --resume continues it again",
            )
        } else {
            None
        }
    }

    /// `--resume`, `--time-budget` and `--trial-budget` are refused with
    /// `--image`, by name (exit 122). A resume admits only an analysis of the
    /// same guest, and an image's guest cannot be shown to be that: the run
    /// arguments name the image as given, and a tag can name another image by
    /// the next invocation, while the program runs from the image's root, which
    /// each run materializes, not from the host's. A budget is refused with it,
    /// since the partial report a budget ends with is continued by a resume.
    pub(crate) fn refuse_resume_with_image(&self) -> anyhow::Result<()> {
        let runopts = RunData::raw_runopts(self);
        let Some(image) = runopts.image() else {
            return Ok(());
        };
        let given: Vec<&str> = [
            (self.resume.is_some(), "--resume"),
            (self.time_budget != budget::TimeBudget::Off, "--time-budget"),
            (
                self.trial_budget != budget::TrialBudget::Off,
                "--trial-budget",
            ),
        ]
        .into_iter()
        .filter_map(|(given, option)| given.then_some(option))
        .collect();
        let Some((last, others)) = given.split_last() else {
            return Ok(());
        };
        let named = if others.is_empty() {
            last.to_string()
        } else {
            format!("{} and {last}", others.join(", "))
        };
        Err(
            anyhow::Error::new(crate::app::container::PolicyRefusal).context(format!(
                "{named} is refused with --image={image}: a resumed analysis must find the guest \
                 it analyzed unchanged, and hermit analyze cannot show that of an image's guest, \
                 whose reference can name another image by the next invocation and whose \
                 program runs from the image's root. Run the analysis with --image and no \
                 budget, or without --image."
            )),
        )
    }

    /// What this analysis is of: what a resume must find unchanged.
    fn identity(&self) -> anyhow::Result<Identity> {
        let hermit = FileIdentity {
            path: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/proc/self/exe")),
            ..FileIdentity::of(Path::new("/proc/self/exe"))?
        };
        let runopts = RunData::raw_runopts(self);
        // An `--image` guest's program runs from the image's root, so no host
        // file identifies it (and a resume is refused, by
        // `refuse_resume_with_image`).
        let program = match runopts.image() {
            Some(_) => None,
            None => runopts
                .program()
                .and_then(find_program)
                .map(|path| FileIdentity::of(&path))
                .transpose()?,
        };
        let unset = || "unset".to_owned();
        let target = vec![
            (
                "--target-stdout".to_owned(),
                self.target_stdout
                    .as_ref()
                    .map_or_else(unset, |regex| regex.as_str().to_owned()),
            ),
            (
                "--target-stderr".to_owned(),
                self.target_stderr
                    .as_ref()
                    .map_or_else(unset, |regex| regex.as_str().to_owned()),
            ),
            (
                "--target-exit-code".to_owned(),
                format!("{:?}", self.target_exit_code),
            ),
        ];
        let search = [
            ("--search", self.search.to_string()),
            ("--prefix-search", self.prefix_search.to_string()),
            ("--minimize", self.minimize.to_string()),
            ("--run-needleman", self.run_needleman.to_string()),
            ("--imprecise-search", self.imprecise_search.to_string()),
            ("--selfcheck", self.selfcheck.to_string()),
            ("--run1-seed", format!("{:?}", self.run1_seed)),
            ("--run2-seed", format!("{:?}", self.run2_seed)),
            ("--jitter-dist", format!("{:?}", self.jitter_dist)),
            (
                "--continuation-timeslice",
                format!("{:?}", self.continuation_timeslice),
            ),
            ("--trial-timeout", format!("{:?}", self.trial_timeout)),
            ("--max-log-bytes", format!("{:?}", self.max_log_bytes)),
            ("--backend", format!("{:?}", self.backend)),
            // The CPU auto admitted, which the run arguments do not show
            // and a check that can change between runs could decide
            // otherwise on a resume: its trials would execute other
            // instructions from the journaled ones. The qualified host
            // facts go beside the name because they are part of that CPU,
            // and the journal key's reproducer does not carry them: a
            // reboot that changed XCR0, or another qualifying host, keeps
            // x86-64-v3 while changing the leaf 0xD and XGETBV answers a
            // guest reads.
            (
                "--cpu-profile",
                self.trial_cpu_profile
                    .as_ref()
                    .map_or_else(unset, |admitted| admitted.profile().name().to_owned()),
            ),
            (
                "--cpu-profile-host",
                self.trial_cpu_profile
                    .as_ref()
                    .and_then(|admitted| admitted.host_facts_digest())
                    .unwrap_or_else(unset),
            ),
        ]
        .into_iter()
        .map(|(option, value)| (option.to_owned(), value))
        .collect();
        let mut records = Vec::new();
        for (option, path) in [
            ("--run1-preemptions", &self.run1_preemptions),
            ("--run2-preemptions", &self.run2_preemptions),
            ("--run1-schedule", &self.run1_schedule),
            ("--run2-schedule", &self.run2_schedule),
        ] {
            if let Some(path) = path {
                records.push((option.to_owned(), FileIdentity::of(path)?));
            }
        }
        // An `--image` guest's environment and directory come from the image's
        // config, which a run materializes, and its command from an
        // Entrypoint/Cmd not resolved here; a resume is refused with it
        // (`refuse_resume_with_image`), so none are taken.
        let (guest_env, guest_cwd) = match runopts.image() {
            Some(_) => (Vec::new(), None),
            None => {
                let (guest_env, guest_cwd) = runopts.guest_inputs()?;
                let guest_env = guest_env
                    .iter()
                    .map(|(name, value)| {
                        (
                            environment_name(name),
                            detcore::Digest::new(std::os::unix::ffi::OsStrExt::as_bytes(
                                value.as_os_str(),
                            ))
                            .to_string(),
                        )
                    })
                    .collect();
                (guest_env, Some(guest_cwd))
            }
        };
        Ok(Identity {
            hermit,
            program,
            run_args: self.run_arg.iter().chain(&self.run_args).cloned().collect(),
            guest_env,
            guest_cwd,
            target,
            search,
            records,
            analyze_seed: self
                .analyze_seed
                .context("the analyze seed is set before the identity is taken")?,
        })
    }

    /// What becomes of analyze's workspace: kept with `--keep-tmp`, with
    /// `--verbose`, whose reproducers name its files, and with `--trial-log`
    /// (or `--guest-log`) above warn, whose per-run logs are in it for the
    /// user to read; removed otherwise.
    fn workspace_retention(&self) -> Retention {
        if self.keep_tmp {
            Retention::Keep {
                because: Some("--keep-tmp"),
            }
        } else if self.verbose {
            Retention::Keep {
                because: Some("--verbose"),
            }
        } else if let Some(option) = self.trial_log_files_option() {
            Retention::Keep {
                because: Some(option),
            }
        } else {
            Retention::Remove
        }
    }

    /// Create our workspace and verify the input run matches the criteria, or find one that does.
    /// Returns the results of the target run.
    fn phase1_establish_target_run(&mut self) -> Result<RunData, Error> {
        let run1data = RunData::new_run1_target(self, "run1_target".to_string())?;
        eprintln!(
            // `to_repro` is already a complete `hermit ... run ...` command.
            ":: {} {}",
            "Studying target execution: ".yellow().bold(),
            run1data.to_repro()
        );

        // Run the target, from its seed or by replaying --run1-preemptions, and
        // record the preemptions and schedule the search works from. A replay
        // of the record is the target run like a seed's: it is measured for the
        // trial bound, and --selfcheck compares its log.
        let mut run1data = run1data.with_preemption_recording();
        run1data.launch()?;
        self.record_endpoint(&run1data);

        if !run1data.is_a_match() {
            if let Some(record) = &self.run1_preemptions {
                bail!(
                    "the replay of --run1-preemptions {} did not meet the target criteria ({}). \
                     A record replays the same only under the run arguments it was recorded \
                     with (after `--`), --seed included: it sets the guest's random and fuzz \
                     seeds and is not stored in the record. --search does not apply to a record; \
                     to search, pass --run1-seed.",
                    record.display(),
                    self.display_criteria()
                );
            }
            let target = self.after_a_first_run_that_missed(|| {
                self.progress.phase(Phase::SearchForTarget);
                self.do_search()
            })?;
            self.record_endpoint(&target);
            Ok(target)
        } else if self.has_filters() {
            eprintln!(
                ":: {}",
                format!(
                    "First run matched target criteria ({}).",
                    self.display_criteria()
                )
                .green()
                .bold(),
            );
            Ok(run1data)
        } else {
            eprintln!(":: {}", "WARNING: run without any --filter arguments, so accepting ALL runs. This is probably not what you wanted.".red().bold());
            Ok(run1data)
        }
    }

    /// Reduce the set of preemptions needed to match the criteria.
    ///
    /// Takes the input (non-minimized) preemptions as a file path and returns the minimized
    /// preemptions as a data structure in memory.
    ///
    /// # Returns
    /// - The on-target run with minimized schedule.
    fn phase2_minimize(
        &self,
        global: &GlobalOpts,
        mut last_run: RunData,
    ) -> anyhow::Result<RunData> {
        if self.minimize {
            // In this scenario we need to work with preemptions.
            self.progress.phase(Phase::Minimize);

            let preempts_path = last_run.preempts_path_out();
            let (min_pr, min_pr_path, min_log_path) = self.minimize(preempts_path, global)?;
            eprintln!(
                ":: {}\n {}",
                "Successfully minimized to these critical interventions:"
                    .green()
                    .bold(),
                truncated(1000, serde_json::to_string(&min_pr).unwrap())
            );

            // TEMP: construct a RunData post-facto, until we finish the minimize overhaul:
            let runname = "minimized".to_string();
            let min_run = RunData::from_minimize_output(
                self,
                runname,
                last_run.runopts.clone(),
                min_pr,
                min_pr_path,
                min_log_path,
            );
            Ok(min_run)
        } else {
            // In this scenario we only care about event traces, and never really need to work with
            // preemptions.  Still, we'll need to do another run to record the trace.
            Ok(last_run)
        }
    }

    /// A weaker log difference that does not expect certain lines to be conserved in preemption replay.
    fn log_diff_preemption_replay(
        &self,
        global: &GlobalOpts,
        run1_log_path: &Path,
        run2_log_path: &Path,
    ) -> ExitStatus {
        if self.verbose {
            yellow_msg("[comparing] with log-diff command:");
            eprintln!(
                "    hermit log-diff --record-envelope=all-records-v1 \
                 --ignore-lines=CHAOSRAND {} {}",
                run1_log_path.display(),
                run2_log_path.display(),
            );
        }
        let mut ldopts = LogDiffCLIOpts::new(run1_log_path, run2_log_path);
        ldopts.more.ignore_lines = vec!["CHAOSRAND".to_string(), "SCHEDRAND".to_string()];
        ldopts.main(global)
    }

    /// Optionally do an extra run to verify that preemptions replay and yield the exact same
    /// execution.a
    pub fn phase3_strict_preempt_replay_check(
        &self,
        global: &GlobalOpts,
        min_run: &mut RunData,
    ) -> Result<(), Error> {
        min_run.require_complete_output()?;
        let min_log_path = &min_run.log_path().unwrap().to_path_buf();
        let min_preempts_path = min_run.preempts_path_out().to_path_buf();

        if self.selfcheck {
            self.progress.phase(Phase::Selfcheck);
            yellow_msg("[selfcheck] Verifying target run preserved under preemption-replay");

            let runname = "run1b_selfcheck";
            let run1b = RunData::new_run1_replay(self, runname.to_string(), &min_run.runopts)?;
            let mut run1b = self
                .replaying_the_target_record(run1b, min_preempts_path.clone())
                .with_preemption_recording();
            eprintln!("    {}", run1b.to_repro());

            run1b.launch()?;
            yellow_msg("[selfcheck] Comparing output from additional run (run1 vs run1b)");
            let run1b_log_path = run1b.log_path().unwrap();
            let status = self.log_diff_preemption_replay(global, min_log_path, run1b_log_path);

            let matched = run1b.is_a_match();
            let run1b_preempts_path = run1b.preempts_path_out();
            selfcheck_conclusion(matched, status.success(), || {
                preempt_files_equal(&min_preempts_path, run1b_preempts_path)
                    .then_some(())
                    .ok_or_else(|| {
                        format!(
                            "The preemptions recorded by the additional run did not match the \
                             preemptions replayed (no fixed point): {} vs {}",
                            min_preempts_path.display(),
                            run1b_preempts_path.display(),
                        )
                    })
            })?;

            eprintln!(
                ":: {}",
                "Identical executions confirmed between target run and its preemption-based replay."
                    .green()
                    .bold()
            );
        }
        Ok(())
    }

    /// Once we have the target MATCHING run in hand (usually crashing/failing), we need to
    /// determine which baseline, non-matching run to use. Then we need to extract the schedule from
    /// it.
    ///
    /// Returns a path to a file containing recorded schedule events for the baseline run.
    pub fn phase4_choose_baseline_sched_events(
        &mut self,
        matching_pr: PreemptionRecord,
    ) -> anyhow::Result<RunData> {
        self.progress.phase(Phase::Baseline);
        if self.minimize {
            // Enforced by the clap conflicts_with annotations:
            assert!(self.run2_seed.is_none());
            assert!(self.run2_preemptions.is_none());
            assert!(self.run2_schedule.is_none());

            // If we're minimizing, then we know that ALL interventions in the schedule are critical.
            // Thus omitting any of them is sufficient to exit the target schedule space.
            // Omitting the last one should yield the lowest distance match/non-match schedule pair.
            let newrun = knock_out_until_missed(matching_pr, |ix, knocked_out| {
                let runname = format!("run2_baseline_try{:03}", ix);
                let (still_matching, newrun) =
                    self.save_nearby_non_matching_sched_events(&runname, knocked_out)?;
                Ok((!still_matching).then_some(newrun))
            })?;
            self.record_endpoint(&newrun);
            Ok(newrun)
        } else {
            let runname = "run2_baseline".to_string();
            let mut newrun = RunData::new_baseline(self, runname)?.with_preemption_recording();

            // Tweak the runopts according to several different scenarios:
            let ro = &mut newrun.runopts;
            let from_where;
            if let Some(seed) = self.run2_seed {
                // Replay from seed to record schedule.
                ro.det_opts.det_config.seed = seed;
                from_where = "--run2-seed";
            } else if let Some(path) = &self.run2_preemptions {
                // Replay from preemption record to record schedule.
                ro.det_opts.det_config.replay_preemptions_from = Some(path.clone());
                RunData::draw_no_instruction_offsets(ro);
                // TODO: if the file already contains a schedule, we don't need to rerun it.
                // Unless selfcheck is specified.
                from_where = "--run2-preemptions";
            } else if let Some(path) = &self.run2_schedule {
                if self.selfcheck {
                    // TODO: Don't trust the recorded schedule is a baseline, replay and check it.
                }
                let runname = "from_existing_run2_schedule".to_string();
                let fakerun = RunData::from_schedule_trace(self, runname, ro.clone(), path.clone());
                return Ok(fakerun);
            } else {
                from_where = "non-chaos (0 extra preemptions) run";

                // Otherwise we just assume that a *baseline* (non-chaos) run will do the trick.
                ro.det_opts.det_config.chaos = false;
                RunData::draw_no_instruction_offsets(ro);
            }
            newrun.launch()?;
            self.record_endpoint(&newrun);
            eprintln!(
                ":: Recorded schedule from {} as baseline run ({})",
                from_where,
                newrun
                    .sched_path_out()
                    .file_name()
                    .unwrap()
                    .to_string_lossy(),
            );
            if newrun.is_a_match() {
                Err(AnalyzePrecondition::baseline_not_reproduced(
                    "Expectations not met... baseline run matched target criteria when it should \
                     not.",
                )
                .into())
            } else {
                eprintln!("Good: baseline run does not match criteria (e.g. pass not fail).");
                Ok(newrun)
            }
        }
    }

    /// Perform the binary search through schedule-space, identifying critical events.
    ///
    /// Each trial replays its schedule with the callback checkpoints of the
    /// part it shares with the `target` or `baseline` record
    /// ([`trial_record_from`](crate::analyze::rundata::trial_record_from)):
    /// an endpoint replayed whole keeps all of them, and a spliced schedule
    /// keeps those its unchanged prefix reaches, so its slices end where the
    /// recording's did up to the first edit.
    pub fn phase5_bisect_traces(
        &self,
        target: &PreemptionRecord,
        baseline: &PreemptionRecord,
    ) -> anyhow::Result<CriticalSchedule> {
        self.phase5_bisect_traces_with(target.schedevents(), baseline.schedevents(), |i, sched| {
            let runname = format!("bisect_round_{:0wide$}", i, wide = 3);
            let mut newrun = RunData::new_baseline(self, runname)?
                .with_schedule_replay() // Default input path
                .with_schedule_recording(); // Default output path
            // Prepare the next synthetic schedule on disk:
            self.write_trial_schedule_from(
                sched.to_owned(),
                &[target, baseline],
                newrun.sched_path_in(),
            )?;

            if self.verbose {
                eprintln!(
                    ":: {}, repro command{}:\n    {}",
                    format!("Testing execution during search (#{})", i)
                        .yellow()
                        .bold(),
                    if self.keep_tmp {
                        ""
                    } else {
                        " (its schedules are removed after the trial; --keep-tmp keeps them)"
                    },
                    newrun.to_repro(),
                );
            }

            newrun
                .launch()
                .map_err(|error| incomplete_trial(error, &newrun.root_path()))?;
            let path = newrun.sched_path_out().to_path_buf();
            let record = PreemptionReader::try_new(&path)?.into_inner();
            RunData::require_complete_record(&record, &path)?;
            // A trial whose recording states another identity than its
            // endpoints ends the search: its coordinates count differently.
            combined_identity(
                ("the bisection endpoints", target.identity()),
                (&newrun.sched_out_file_name(), record.identity()),
            )
            .map_err(anyhow::Error::msg)?;
            // Only a completed trial contributes its realized schedule and jumps.
            self.time_skip_sources.lock().unwrap().remember(&record);
            let completed = CompletedScheduleTrial {
                target_met: newrun.is_a_match(),
                schedule: record.into_global(),
            };
            newrun.discard_schedules();
            Ok(completed)
        })
    }

    /// Run the production trial adapter and search with the supplied launcher.
    /// The launcher returns an observed outcome and trace only after completion.
    fn phase5_bisect_traces_with(
        &self,
        target: &[SchedEvent],
        baseline: &[SchedEvent],
        mut launch: impl FnMut(usize, &[SchedEvent]) -> anyhow::Result<CompletedScheduleTrial>,
    ) -> anyhow::Result<CriticalSchedule> {
        self.progress.phase(Phase::Bisect);
        let endpoints = events_digest(&[baseline, target]);
        let resumed = self.resumable_interval(&endpoints);
        let resume = resumed.as_ref().map(|(resume, ..)| resume);
        let trials = Cell::new(resume.map_or(0, |resume| resume.trials));
        // Unfinished trials have no observed outcome or realized trace. Keep
        // the typed error and the last completed endpoints by ending the search.
        let test_fn = |sched: &[SchedEvent]| -> TrialOutcome {
            trials.set(trials.get() + 1);
            let completed = launch(trials.get(), sched)?;
            if completed.target_met {
                eprintln!(" => Target condition ({})", self.display_criteria());
            } else {
                eprintln!(" => Baseline condition (usually absence of crash)");
            }

            Ok((!completed.target_met, completed.schedule))
        };

        // Only an analysis that journals keeps its interval (`hermit bisect`
        // keeps every trial's schedules anyway).
        let mut interval = if self.journal.is_on() {
            Some(IntervalFiles::new(self.get_tmp()?))
        } else {
            None
        };
        if let Some(interval) = &mut interval
            && resumed.is_none()
        {
            interval.record(self, None, [baseline, target], None, None);
        }
        // TODO: have search_for_critical_schedule borrow only.
        let (start, baseline, target) = match resumed {
            Some((resume, pass, passing, failing)) => (
                SearchStart::Interval {
                    pass,
                    event_level: resume.event_level,
                },
                passing,
                failing,
            ),
            None => (SearchStart::Endpoints, baseline.to_vec(), target.to_vec()),
        };
        let cfg = self.bisect_config();
        let crit = search_for_critical_schedule_observed(
            test_fn,
            baseline,
            target,
            &cfg,
            start,
            &mut |at| {
                if let Some(interval) = &mut interval {
                    let state = SearchState {
                        endpoints: endpoints.clone(),
                        event_level: at.event_level,
                        trials: trials.get(),
                    };
                    interval.record(
                        self,
                        Some(at.pass),
                        [at.passing, at.failing],
                        Some((at.edit_distance, at.swap_distance)),
                        Some(state),
                    );
                }
            },
        )?;
        eprintln!(
            "Critical event of final on-target schedule is {}",
            crit.critical_event_index
        );
        if let Some(warning) = critical_pair_caveat(&crit) {
            eprintln!(":: {} {warning}", "WARNING:".yellow().bold());
        }
        Ok(crit)
    }

    /// `--resume`: the interval the earlier invocation's search had reached
    /// between `endpoints` (`events_digest` of the baseline and target
    /// schedules), with its pass and its two schedules, if the progress
    /// names one whose files are whole. The search restarts there: its
    /// trials keep no schedules, so the journal alone could not bring it
    /// back to that pass. With no such interval it starts over, and the
    /// journal answers what it can.
    fn resumable_interval(
        &self,
        endpoints: &str,
    ) -> Option<(IntervalResume, usize, Vec<SchedEvent>, Vec<SchedEvent>)> {
        let interval = self.resumed_progress.as_ref()?.interval.as_ref()?;
        let (Some(pass), Some(resume)) = (interval.pass, interval.resume.clone()) else {
            return None;
        };
        let load = |path: &Path, hash: &str| match PreemptionReader::try_new(path) {
            Ok(reader) => {
                let events = reader.into_inner().into_global();
                (events_digest(&[&events]) == hash).then_some(events)
            }
            Err(error) => {
                eprintln!(
                    ":: The earlier invocation's interval schedule {} cannot be read: {error:#}.",
                    path.display()
                );
                None
            }
        };
        let loaded = (resume.endpoints == endpoints)
            .then(|| {
                Some((
                    load(&interval.passing, &resume.passing_hash)?,
                    load(&interval.failing, &resume.failing_hash)?,
                ))
            })
            .flatten();
        let Some((passing, failing)) = loaded else {
            eprintln!(
                ":: The earlier invocation's search interval (pass {pass}) is not this search's, \
                 or its schedules are not whole; the search starts from its endpoints."
            );
            return None;
        };
        eprintln!(
            ":: Resuming the search at pass {pass}, from the interval the earlier invocation \
             reached ({} and {} events, {}); its {} trials do not run again.",
            passing.len(),
            failing.len(),
            interval.edit_distance.map_or_else(
                || "distance not measured".to_owned(),
                |edit| format!("edit distance {edit}")
            ),
            resume.trials,
        );
        Some((resume, pass, passing, failing))
    }

    /// Bisect a known passing/failing schedule pair and report the critical event ordering.
    pub fn bisect_schedule_pair(
        &mut self,
        good: PreemptionRecord,
        bad: PreemptionRecord,
    ) -> anyhow::Result<ExitStatus> {
        // Bisect keeps its workspace, and says where when it exits.
        let _workspace = self.phase0_initialize(Retention::Keep { because: None })?;
        eprintln!(
            ":: Beginning schedule bisection using good/bad endpoints ({} / {} events)",
            good.schedevents().len(),
            bad.schedevents().len(),
        );

        let critical = self.phase5_bisect_traces(&bad, &good)?;
        let index = critical.critical_event_index;
        if index == 0 || index >= critical.failing_schedule.len() {
            bail!("schedule search returned an invalid critical event index {index}");
        }

        println!("\n---------------- hermit bisect result ----------------");
        println!("Schedule divergence localized at bad event #{index}:");
        println!(
            "  preceding event #{}: {}",
            index - 1,
            critical.failing_schedule[index - 1]
        );
        println!(
            "  critical event  #{index}: {}",
            critical.failing_schedule[index]
        );
        let report = self.phase6_record_outputs(critical, &[&bad, &good], None)?;
        println!("Swapping these adjacent events reproduces the good outcome.");
        if let Some(path) = &self.report_file {
            let text = serde_json::to_string_pretty(&report)?;
            std::fs::write(path, text)?;
            eprintln!(":: Final bisection report written to {}", path.display());
        }

        Ok(ExitStatus::SUCCESS)
    }

    fn generate_context(
        sched: &[SchedEvent],
        critical_event_index: usize,
        window_size: usize,
    ) -> String {
        let mut additional_context = "Execution context for the critical events (*):\n".to_string();
        {
            let start = critical_event_index - 1;
            let start = start - cmp::min(window_size, start);
            let end = cmp::min(critical_event_index + window_size + 1, sched.len());

            for (ix, item) in sched.iter().enumerate().take(end).skip(start) {
                additional_context.push_str(&format!(
                    "  {} {}\n",
                    if ix == critical_event_index || ix == critical_event_index - 1 {
                        "*"
                    } else {
                        " "
                    },
                    item
                ));
            }
        }
        additional_context
    }

    /// Record the schedules on disk as reproducers and report stack-traces of
    /// critical events. `target_run` is the workspace root of the run whose
    /// schedule was the search's target endpoint, if one ran.
    pub fn phase6_record_outputs(
        &self,
        crit: CriticalSchedule,
        sources: &[&PreemptionRecord],
        target_run: Option<&Path>,
    ) -> Result<Report, Error> {
        self.phase6_record_outputs_with(crit, sources, target_run, RunData::launch)
    }

    /// [`Self::phase6_record_outputs`], with `launch` running each
    /// stack-trace replay.
    fn phase6_record_outputs_with(
        &self,
        crit: CriticalSchedule,
        sources: &[&PreemptionRecord],
        target_run: Option<&Path>,
        launch: impl Fn(&mut RunData) -> anyhow::Result<()>,
    ) -> Result<Report, Error> {
        let tmp_dir = self.get_tmp()?;
        let CriticalSchedule {
            failing_schedule,
            passing_schedule,
            critical_event_index,
        } = crit;
        self.progress.phase(Phase::StackTraces);

        let runname1 = "final_target_for_stacktraces";
        let runname2 = "final_baseline_for_stacktraces";
        let final_failing_path = tmp_dir.join(runname1).with_extension(SCHED_EXT);
        let final_passing_path = tmp_dir.join(runname2).with_extension(SCHED_EXT);

        let passing_context = Self::generate_context(
            &passing_schedule,
            critical_event_index,
            self.execution_context,
        );
        let failing_context = Self::generate_context(
            &failing_schedule,
            critical_event_index,
            self.execution_context,
        );

        self.write_final_schedules(
            failing_schedule.clone(),
            &final_failing_path,
            passing_schedule.clone(),
            &final_passing_path,
            sources,
        );

        let mut header = String::new();
        header.push_str("These two operations, on different threads, are RACING with eachother.\n");
        header.push_str(&format!(
            "The order of events (#{} and #{} in the schedule) determines the program outcome.\n",
            critical_event_index - 1,
            critical_event_index,
        ));
        header.push_str(
            "You must add synchronization to prevent these operations from racing, or give them a different order.\n",
        );

        if self.is_vanilla_criteria() {
            header.push_str(
                "Attached are the stacktraces in the PASSING order, but flipping the order of the two events makes the program FAIL (nonzero exit).\n",
            );
        } else {
            header.push_str(&format!(
                "Attached are the stacktraces in the baseline order, while flipping the order makes the program exhibit the target criteria ({}).\n",
                self.display_criteria()
            ));
        }

        // Both schedules are replayed: the passing schedule's events
        // #index - 1 and #index are the failing schedule's #index and
        // #index - 1, so each racing operation's stack can come from either
        // replay when the other one leaves its schedule first.
        // The schedules agree before event #index - 1, where the racing
        // accesses' window starts.
        let trace_from = self.race_trace_from(critical_event_index - 1);
        let mut baseline = self.replay_for_stacks(
            runname2,
            &final_passing_path,
            &passing_schedule,
            critical_event_index,
            trace_from.map(|from| ("baseline", from)),
            &launch,
        )?;
        let mut target = self.replay_for_stacks(
            runname1,
            &final_failing_path,
            &failing_schedule,
            critical_event_index,
            trace_from.map(|from| ("target", from)),
            &launch,
        )?;
        require_repeated_outcomes(
            &[
                (runname2, false, baseline.met_target),
                (runname1, true, target.met_target),
            ],
            &format!("{runname2} and {runname1}"),
        )?;
        if let Some(change) = target_run.and_then(|run| {
            changed_output(
                run,
                &tmp_dir.join(runname1),
                [
                    ("stdout", self.target_stdout.as_ref()),
                    ("stderr", self.target_stderr.as_ref()),
                ],
            )
        }) {
            eprintln!(":: {} {change}", "WARNING:".yellow().bold());
            header.push_str(&format!("Note: {change}\n"));
        }
        let [stack1, stack2] = merge_stacks(
            &baseline,
            &target,
            critical_event_index,
            [
                passing_schedule[critical_event_index - 1].dettid,
                passing_schedule[critical_event_index].dettid,
            ],
        );
        for (which, stack, event) in [
            ("stack1", &stack1, critical_event_index - 1),
            ("stack2", &stack2, critical_event_index),
        ] {
            match stack {
                Some((_, source)) => header.push_str(&format!("{which} is from {source}.\n")),
                None => {
                    let target_event = 2 * critical_event_index - 1 - event;
                    let reason =
                        missing_stack_reason(which, (event, target_event), &baseline, &target);
                    eprintln!(":: {} {reason}", "WARNING:".yellow().bold());
                    header.push_str(&format!("{reason}\n"));
                }
            }
        }
        let (stack1, stack2) = (
            stack1.map(|(stack, _)| stack),
            stack2.map(|(stack, _)| stack),
        );
        let target_met = target.met_target;
        let racing_accesses = match (target.traced.take(), baseline.traced.take()) {
            (Some(target), Some(baseline)) => {
                let realized = target.realized_path.clone();
                let baseline_realized = baseline.realized_path.clone();
                Some(self.racing_accesses(
                    critical_event_index - 1,
                    target,
                    baseline,
                    target_met,
                    |runname| {
                        Ok(RunData::new_baseline(self, runname.to_string())?
                            .with_schedule_replay_from(realized.clone()))
                    },
                    // A candidate's check replays a schedule of the run it
                    // checks under the callback checkpoints of that run's
                    // recording, up to where the edit starts, then continues
                    // without chaos at the trials' timeslice.
                    |runname, role, edited, unchanged, replay| {
                        let path = if role == "baseline" {
                            &baseline_realized
                        } else {
                            &realized
                        };
                        let recorded = Recording::read(path)
                            .and_then(|recording| recording.into_legacy("a race candidate's check"))
                            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
                        let edited = candidate_check_record(&recorded, unchanged, edited)?;
                        self.prefix_trial(runname, &edited, replay, self.trial_max_timeslice()?)
                    },
                ))
            }
            _ => None,
        };

        // Also print to the screen, the branch-counter caveat first: the
        // report must not read as reproducible where its trials may not
        // have been.
        println!(
            "\n------------------------------ hermit analyze report ------------------------------"
        );
        if let Some(warning) = &self.branch_counter_warning {
            println!("{warning}");
        }
        println!("{}", header);
        Self::print_stack("stack1", &stack1);
        Self::print_stack("stack2", &stack2);
        Self::print_racing_accesses(&racing_accesses);
        println!("\n{}", passing_context);

        if self.verbose {
            println!(
                "\n----------------------- stacks from final on-target run -----------------------"
            );
            Self::print_stack(
                &format!("event #{} (stack2's operation)", critical_event_index - 1),
                &target.stacks[0],
            );
            Self::print_stack(
                &format!("event #{critical_event_index} (stack1's operation)"),
                &target.stacks[1],
            );
            println!("\n{}", failing_context);
        }

        Ok(Report {
            verdict: Verdict::CriticalEvents,
            verdict_reason: None,
            header,
            additional_context: passing_context,
            baseline_run: true,
            critical_event1: Some(ReportCriticalEvent {
                event_index: critical_event_index - 1,
                stack: stack1,
            }),
            critical_event2: Some(ReportCriticalEvent {
                event_index: critical_event_index,
                stack: stack2,
            }),
            branch_counter_warning: self.branch_counter_warning.clone(),
            deciding_event: None,
            racing_accesses,
            partial: None,
        })
    }

    /// Print the report's "Racing accesses" block, when there is one.
    fn print_racing_accesses(racing: &Option<RacingAccesses>) {
        if let Some(racing) = racing {
            println!("\n{}", render_racing_accesses(racing));
        }
    }

    fn print_stack(which: &str, m_stack: &Option<PrettyBacktrace>) {
        if let Some(s) = m_stack {
            println!("{}", s);
        } else {
            println!(" ({} not available) ", which);
        }
    }

    /// Everything `main` does before phase 0 creates the workspace: a
    /// refusal here starts nothing.
    fn prepare(&mut self, global: &GlobalOpts) -> anyhow::Result<()> {
        self.apply_global(global);
        self.refuse_unsupervised_log_cap()?;
        self.refuse_options_trials_do_not_apply()?;
        self.refuse_outputs_trials_overwrite()?;
        self.refuse_unqualified_trial_timeout()?;
        self.refuse_unenforceable_trial_timeout()?;
        self.refuse_resume_with_image()?;
        self.install_trial_pmu_config()?;
        self.admit_branch_counter(&mut crate::app::tracing::write_stderr_diagnostic)?;
        self.admit_trial_cpu_profile()?;
        if let Some(notice) =
            self.small_trial_max_timeslice_notice(crate::app::run::installed_skid_margin)
        {
            crate::app::tracing::write_stderr_diagnostic(&notice);
        }
        if let Some(notice) = self.trial_unmonitored_startup_notice() {
            crate::app::tracing::write_stderr_diagnostic(&notice);
        }
        // `--run1-schedule` and `--run2-schedule` parse but have no
        // implementation. Refuse them before any workspace or trial, rather
        // than panicking here.
        let unimplemented: Vec<&str> = [
            (self.run1_schedule.is_some(), "--run1-schedule"),
            (self.run2_schedule.is_some(), "--run2-schedule"),
        ]
        .into_iter()
        .filter_map(|(given, option)| given.then_some(option))
        .collect();
        if !unimplemented.is_empty() {
            return Err(
                anyhow::Error::new(crate::app::container::PolicyRefusal).context(format!(
                    "hermit analyze does not implement {}. Identify a run by a preemption record \
                 (--run1-preemptions or --run2-preemptions, written by `hermit run \
                 --record-preemptions-to`) or by a seed (--run1-seed or --run2-seed).",
                    unimplemented.join(" or ")
                )),
            );
        }
        // The trials that replay these records start from the epoch they were
        // recorded under (https://github.com/rrnewton/hermit/issues/3870).
        let run1 = self.run1_preemptions.clone();
        let run2 = self.run2_preemptions.clone();
        let recordings: Vec<(&str, &Path)> = [
            ("--run1-preemptions", run1.as_deref()),
            ("--run2-preemptions", run2.as_deref()),
        ]
        .into_iter()
        .filter_map(|(option, path)| Some((option, path?)))
        .collect();
        // First: a recording of a format this Hermit does not read is
        // refused before anything else is read from it.
        self.refuse_unread_record_formats(&recordings)?;
        Self::refuse_recordings_numbered_apart(&recordings)?;
        self.adopt_recorded_epoch(&recordings)?;
        // Every trial charges expired timed waits as the target did.
        self.adopt_expired_wait_charge(run1.as_deref())?;
        // Every trial registers queued sleeps as the target did.
        self.adopt_sleep_registration(run1.as_deref())?;
        // Every trial runs under the timeslice its recordings drew.
        self.adopt_recorded_timeslice(&recordings)?;
        self.refuse_unsound_continuation_timeslice()?;
        self.refuse_recordings_under_another_pipe_wake_latency(&recordings)?;
        self.adopt_instruction_offsets(&recordings)?;
        self.prepare_trial_guest_ids(&recordings)?;
        self.refuse_unadmitted_rcb_histories(&recordings)
    }

    /// Take the settings `analyze` inherits from the global options: every
    /// trial runs on the globally selected backend
    /// (`hermit --backend <BACKEND> analyze ...`) and charges the invocation's
    /// shared `--max-log-bytes` budget.
    pub fn apply_global(&mut self, global: &GlobalOpts) {
        self.backend = global.backend;
        self.max_log_bytes = global.max_log_bytes;
        self.log_budget = global.log_budget();
    }

    pub fn main(&mut self, global: &GlobalOpts) -> anyhow::Result<ExitStatus> {
        // The budget counts from here, before anything that takes time.
        self.budget = Budget::new(self.time_budget, self.trial_budget);
        // Every trial reads the one property snapshot this invocation takes
        // (`RunOpts::take_property_snapshot`); it goes when analyze ends.
        let _remove_property_snapshot = crate::app::property_snapshot::RemoveOnExit;
        self.prepare(global)?;
        let _watchdog = self.max_memory.enforce("hermit analyze")?;
        // From here SIGTERM, SIGINT and SIGHUP end the run in progress and
        // the analysis, which then removes what it created like any other
        // ending, and the process dies of the signal (`raise_or_exit`).
        let stop_signals = StopSignals::install()?;
        let mut workspace = match self.resume.clone() {
            Some(resumed) => self.phase0_resume(&resumed)?,
            None => {
                let workspace = self.phase0_initialize(self.workspace_retention())?;
                self.start_checkpoint()?;
                workspace
            }
        };
        let result = self.analyze(global);
        // An analysis that ends with an error keeps its workspace: the error
        // can name trial files and diagnostics in it (`incomplete_trial`, and
        // the checks that the final replays repeat the search's outcomes).
        // One a stop signal ended removes what it created, as before.
        if let Err(error) = &result
            && error.downcast_ref::<Stopped>().is_none()
            && stop::check().is_ok()
            && self.workspace_retention() == Retention::Remove
        {
            workspace.keep("the error above can name files in it");
        }
        if let Some(because) = self.keep_workspace_because(&result) {
            workspace.keep(because);
        }
        drop(workspace);
        // Restored before the last check, so a signal from here on has its
        // default action rather than being recorded too late to act on.
        drop(stop_signals);
        let Err(Stopped(signal)) = stop::check() else {
            return result;
        };
        match result {
            Err(error) if error.downcast_ref::<Stopped>().is_none() => note(&format!(
                ":: hermit analyze stopped on {signal}, after this error: {error:#}"
            )),
            _ => note(&format!(":: hermit analyze stopped on {signal}.")),
        }
        Ok(ExitStatus::Signaled(signal, false))
    }

    /// The analysis, in the workspace phase 0 created; a partial report
    /// (exit 120) when a budget ends it first.
    fn analyze(&mut self, global: &GlobalOpts) -> anyhow::Result<ExitStatus> {
        let result = self.analyze_steps(global);
        self.end_on_budget(result)
    }

    /// `result`, or the partial report when a budget ended the analysis.
    fn end_on_budget(&mut self, result: anyhow::Result<ExitStatus>) -> anyhow::Result<ExitStatus> {
        match result {
            Err(error) => match error.downcast::<BudgetExpired>() {
                Ok(expired) => self.report_partial(expired),
                Err(error) => Err(error),
            },
            done => done,
        }
    }

    /// The report of an analysis a budget ended: why and where it stopped,
    /// its best answer so far from the progress (`checkpoint`), the stacks of
    /// the default search's pair when two replays fit the grace period, and
    /// how to continue. Exits [`hermit::HERMIT_ANALYZE_PARTIAL_EXIT`].
    fn report_partial(&mut self, expired: BudgetExpired) -> anyhow::Result<ExitStatus> {
        let progress = self.progress.snapshot();
        let workspace = self.get_tmp()?.to_path_buf();
        let budget = self.budget.clone();
        let elapsed = budget.elapsed();
        let in_workspace = |path: &Path| {
            path.strip_prefix(&workspace)
                .unwrap_or(path)
                .display()
                .to_string()
        };

        let mut header = format!(
            "PARTIAL RESULT. hermit analyze reached its {}{} after {} s, while {}, so what \
             follows is its best answer so far, not the critical events.\n",
            expired.kind.option(),
            match expired.kind {
                BudgetKind::TimeBudget =>
                    budget
                        .time_limit()
                        .map_or_else(String::new, |limit| format!(
                            " ({})",
                            budget::describe(limit)
                        )),
                BudgetKind::TrialBudget => budget
                    .trial_limit()
                    .map_or_else(String::new, |limit| format!(" ({limit} runs)")),
            },
            elapsed.as_secs(),
            progress.phase.describe(),
        );
        if let Some(run) = &expired.cut {
            header.push_str(&format!(
                "The budget cut {run} short; its outcome is not counted, and a resumed analysis \
                 runs it again.\n"
            ));
        }
        let mut replay_commands = Vec::new();
        let mut critical = [None, None];
        let mut stacks =
            "not applicable: the default search had no pair of schedules yet".to_owned();
        // The event the report's structured fields name: where the default
        // search's closest pair first differs, while it searches. Otherwise
        // they are left out.
        let critical_index = match &progress.interval {
            Some(interval) if progress.phase == Phase::Bisect => Some(interval.common_prefix),
            _ => None,
        };
        if progress.phase == Phase::StackTraces {
            // Only the final replays, once they repeat the search's outcomes,
            // let analyze report what the search found.
            header.push_str(
                "The search had finished, but its final replays, which must repeat its outcomes \
                 before analyze reports a decision, did not finish within the budget, so this \
                 report names none; --resume runs them.\n",
            );
            stacks = "not taken: the budget ran out during the final replays; --resume takes them"
                .to_owned();
        } else if let Some(interval) = &progress.interval
            && progress.phase == Phase::Bisect
        {
            header.push_str(&format!(
                "The closest pair the default search found{}: a schedule whose replay misses the \
                 target ({}, {} events) and one whose replay meets it ({}, {} events){}. ",
                match interval.pass {
                    Some(pass) => format!(" in {} passes", pass),
                    None => " (its endpoint runs; the search had not replayed them yet)".to_owned(),
                },
                in_workspace(&interval.passing),
                interval.passing_events,
                in_workspace(&interval.failing),
                interval.failing_events,
                match (interval.edit_distance, interval.swap_distance) {
                    (Some(edit), Some(swap)) => {
                        format!(", at edit distance {edit} and swap distance {swap}")
                    }
                    _ => String::new(),
                },
            ));
            header.push_str(&format!(
                "They agree on their first {} events, so the deciding event is event #{} or a \
                 later one: {}.\n",
                interval.common_prefix,
                interval.common_prefix,
                match (&interval.passing_event, &interval.failing_event) {
                    (Some(passing), Some(failing)) => format!(
                        "there the passing schedule runs {passing}, and the failing one {failing}"
                    ),
                    _ => "there one of them has already ended".to_owned(),
                }
            ));
            for (which, path) in [
                ("passing", &interval.passing),
                ("failing", &interval.failing),
            ] {
                // Each its own name, so that the two can run at once.
                replay_commands.push(
                    RunData::new_baseline(self, format!("interval_{which}_replay"))?
                        .with_schedule_replay_from(path.clone())
                        .to_repro(),
                );
            }
            let taken;
            (critical, taken) = self.partial_stacks(interval);
            stacks = taken;
            header.push_str(&format!("Stack traces: {stacks}.\n"));
        } else if let Some(bracket) = &progress.bracket
            && progress.phase == Phase::PrefixSearch
        {
            stacks = "not taken: a prefix search's bracket names a range of events".to_owned();
            header.push_str(&describe_bracket(bracket));
            for run in [&bracket.misses_run, &bracket.meets_run]
                .into_iter()
                .flatten()
            {
                if let Ok(command) =
                    std::fs::read_to_string(workspace.join(run).with_extension("repro"))
                {
                    replay_commands.push(command.trim_end().to_owned());
                }
            }
        } else {
            header.push_str(
                "The analysis had not reached its search yet, so there is no pair of schedules or \
                 bracket to report.\n",
            );
        }
        let runs_from_journal = self.journal.answered();
        header.push_str(&format!(
            "This invocation started {} runs{}.\n",
            budget.trials_started(),
            if runs_from_journal > 0 {
                format!(" and took {runs_from_journal} from the journal of an earlier one")
            } else {
                String::new()
            }
        ));
        let resume_command = resume_command(&workspace);
        header.push_str(&format!(
            "The workspace is kept: {}\nContinue the analysis with (add a budget to bound it \
             again):\n  {resume_command}\n",
            workspace.display()
        ));

        let [critical1, critical2] = critical;
        let report = Report {
            verdict: Verdict::Partial,
            verdict_reason: None,
            header: header.clone(),
            additional_context: String::new(),
            baseline_run: true,
            critical_event1: critical_index.map(|event_index| ReportCriticalEvent {
                event_index,
                stack: critical1,
            }),
            critical_event2: critical_index.map(|event_index| ReportCriticalEvent {
                event_index,
                stack: critical2,
            }),
            branch_counter_warning: self.branch_counter_warning.clone(),
            deciding_event: None,
            racing_accesses: None,
            partial: Some(PartialReport {
                reason: expired.kind,
                phase: progress.phase,
                elapsed_seconds: elapsed.as_secs(),
                time_budget_seconds: budget.time_limit().map(|limit| limit.as_secs()),
                runs_started: budget.trials_started(),
                trial_budget: budget.trial_limit(),
                runs_from_journal,
                cut_run: expired.cut.clone(),
                interval: progress.interval.clone(),
                bracket: progress.bracket.clone(),
                stacks,
                replay_commands,
                workspace: workspace.clone(),
                resume_command,
            }),
        };
        println!(
            "\n------------------------- hermit analyze report (PARTIAL) -------------------------"
        );
        if let Some(warning) = &self.branch_counter_warning {
            println!("{warning}");
        }
        println!("{header}");
        for (event, schedule) in [
            (&report.critical_event1, "passing"),
            (&report.critical_event2, "failing"),
        ] {
            if let Some(ReportCriticalEvent {
                event_index,
                stack: Some(stack),
            }) = event
            {
                println!("The {schedule} schedule's thread at event #{event_index}:");
                println!("{stack}");
            }
        }
        note(&format!(
            "HERMIT_ANALYZE_PARTIAL class={} phase={} workspace={}",
            expired.kind.class(),
            serde_json::to_value(progress.phase)
                .ok()
                .and_then(|phase| phase.as_str().map(str::to_owned))
                .unwrap_or_default(),
            workspace.display()
        ));
        if let Some(path) = &self.report_file {
            std::fs::write(path, serde_json::to_string(&report)?)
                .with_context(|| format!("cannot write the report to {}", path.display()))?;
            eprintln!(
                ":: {}\n {}",
                "Partial analysis report written to:".yellow().bold(),
                path.display()
            );
        }
        self.partial_report_written = true;
        Ok(ExitStatus::Exited(hermit::HERMIT_ANALYZE_PARTIAL_EXIT))
    }

    /// The stacks of the threads the two schedules of the default search's
    /// `interval` run at the first event at which they differ, and what the
    /// report says about them. They are taken only when two replays as slow
    /// as the slowest endpoint run fit the grace period after the budget ran
    /// out ([`Budget::stack_grace`]), and each replay is bounded by what is
    /// left of it.
    fn partial_stacks(&self, interval: &BisectInterval) -> ([Option<PrettyBacktrace>; 2], String) {
        let grace = self.budget.stack_grace();
        let fits = self
            .endpoints
            .slowest
            .is_some_and(|slowest| slowest * 2 <= grace);
        if !fits {
            return (
                [None, None],
                format!(
                    "not taken: two replays as slow as the slowest endpoint run ({}) do not fit \
                     the grace period of {} s after the budget ran out (min(120 s, 5% of \
                     --time-budget)); the replay commands below take them",
                    self.endpoints
                        .slowest
                        .map_or("not measured".to_owned(), |slowest| format!(
                            "{} s",
                            slowest.as_secs()
                        )),
                    grace.as_secs()
                ),
            );
        }
        self.budget.open_grace(grace);
        let mut stacks = [None, None];
        let mut missing = Vec::new();
        for (slot, (which, path)) in [
            ("passing", &interval.passing),
            ("failing", &interval.failing),
        ]
        .into_iter()
        .enumerate()
        {
            let taken = (|| -> anyhow::Result<Option<PrettyBacktrace>> {
                let mut run = RunData::new_baseline(self, format!("partial_{which}_stack"))?
                    .with_schedule_replay_from(path.clone());
                let stack_path = run.root_path().with_extension("stack");
                run.runopts.det_opts.det_config.stacktrace_event =
                    vec![(interval.common_prefix as u64, Some(stack_path.clone()))];
                match run.launch() {
                    Ok(()) => {}
                    Err(error) if error.downcast_ref::<RunTimeoutMarker>().is_some() => {}
                    Err(error) => return Err(error),
                }
                Ok(File::open(&stack_path)
                    .ok()
                    .and_then(|file| serde_json::from_reader(file).ok()))
            })();
            match taken {
                Ok(Some(stack)) => stacks[slot] = Some(stack),
                Ok(None) => missing.push(format!("the {which} replay left no stack there")),
                Err(error) if error.downcast_ref::<BudgetExpired>().is_some() => {
                    missing.push(format!(
                        "the {which} replay did not fit the grace period of {} s",
                        grace.as_secs()
                    ));
                }
                Err(error) => missing.push(format!("the {which} replay failed: {error:#}")),
            }
        }
        self.budget.close_grace();
        let said = if missing.is_empty() {
            format!(
                "taken from replays of both schedules within the grace period of {} s",
                grace.as_secs()
            )
        } else {
            format!("partly or not taken: {}", missing.join("; "))
        };
        (stacks, said)
    }

    /// The analysis, in the workspace phase 0 created.
    fn analyze_steps(&mut self, global: &GlobalOpts) -> anyhow::Result<ExitStatus> {
        self.progress.phase(Phase::TargetRun);
        {
            let dummy = RunData::new_baseline(self, "dummy".to_string())?;
            if !dummy.runopts.det_opts.det_config.chaos {
                eprintln!(
                    ":: {} You may want to turn it on explicitly, along with a --max-timeslice that works well for this program.",
                    "WARNING: implicitly activating --chaos.".yellow().bold()
                );
            }
        }

        let run1data = self.phase1_establish_target_run()?;

        let mut min_run = self.phase2_minimize(global, run1data)?;
        self.phase3_strict_preempt_replay_check(global, &mut min_run)?;

        // The record the target endpoint replays, and the one --minimize's
        // baseline knocks a preemption out of, is the record that met the
        // target: a normalized copy renumbers its priorities across the
        // scheduler's fixed ones (the default priority, among others), and
        // can run another schedule. Normalization is written for reading
        // only; analyze keeps using the observed record.
        let (normalized_path, normalized) = min_run.write_normalized_preempts();
        eprintln!(
            ":: {}\n {}",
            format!(
                "Normalized for reading ({}; analyze uses {}), that preemption record \
                 becomes:",
                normalized_path.file_name().unwrap().to_string_lossy(),
                min_run
                    .preempts_path_out()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
            )
            .green()
            .bold(),
            truncated(
                1000,
                serde_json::to_string_pretty(&normalized.clone_preemptions_only()).unwrap()
            )
        );
        let target_preempts = min_run.preempts_out().clone();

        // One endpoint of the bisection search:
        let mut target_endpoint_run = self.save_final_target_sched_events(min_run)?;

        // Endpoints recorded while replaying preemptions ran slices longer
        // than the bound, and every schedule made from them must say so: the
        // prefix search's as well as the bisection's.
        let target_out = target_endpoint_run.sched_path_out().to_owned();
        self.adopt_uncapped_slices(&[target_out.as_path()])?;
        if self.prefix_search {
            return self.prefix_search_and_report(&mut target_endpoint_run);
        }

        // The other endpoint of the bisection search:
        // What we thought was the final_pr can change here:
        let mut baseline_endpoint_run =
            self.phase4_choose_baseline_sched_events(target_preempts)?;

        let baseline_out = baseline_endpoint_run.sched_path_out().to_owned();
        self.adopt_uncapped_slices(&[target_out.as_path(), baseline_out.as_path()])?;
        let baseline_sched_name = baseline_endpoint_run.sched_out_file_name();
        let target_sched_name = target_endpoint_run.sched_out_file_name();
        target_endpoint_run.require_complete_output()?;
        baseline_endpoint_run.require_complete_output()?;
        let target = target_endpoint_run.preempts_out().clone();
        let baseline = baseline_endpoint_run.preempts_out().clone();
        combined_identity(
            (
                &target_sched_name,
                target_endpoint_run.preempts_out().identity(),
            ),
            (
                &baseline_sched_name,
                baseline_endpoint_run.preempts_out().identity(),
            ),
        )
        .map_err(anyhow::Error::msg)?;

        eprintln!(
            ":: {} (event lengths {} / {}): {} {}",
            "Beginning bisection using endpoints".yellow().bold(),
            baseline.schedevents().len(),
            target.schedevents().len(),
            baseline_sched_name,
            target_sched_name,
        );
        let crit_sched = match own_bisection_end(self.phase5_bisect_traces(&target, &baseline))? {
            OwnBisectionEnd::Critical(crit_sched) => crit_sched,
            OwnBisectionEnd::SearchPrefixes(error) => {
                eprintln!(
                    ":: {} {error:#}\n:: Searching within the failing schedule instead \
                     (--prefix-search).",
                    "No single swap separates the endpoints:".yellow().bold(),
                );
                return self.prefix_search_and_report(&mut target_endpoint_run);
            }
        };

        let target_run = target_endpoint_run.root_path();
        let report =
            self.phase6_record_outputs(crit_sched, &[&target, &baseline], Some(&target_run))?;
        self.write_report_and_exit(report)
    }

    /// `--prefix-search` over the target endpoint's schedule, and its report.
    fn prefix_search_and_report(
        &self,
        target_endpoint_run: &mut RunData,
    ) -> anyhow::Result<ExitStatus> {
        let target = target_endpoint_run.preempts_out().clone();
        eprintln!(
            ":: {} ({} events): {}",
            "Beginning prefix search within the target schedule"
                .yellow()
                .bold(),
            target.schedevents().len(),
            target_endpoint_run.sched_out_file_name(),
        );
        let searched = self.phase5_prefix_search(&target);
        self.finish_prefix_search(searched)
    }

    /// Report what the prefix search `searched` found: the deciding event, or
    /// a verdict that names none, which completes the analysis too. Any other
    /// error ends it.
    pub(super) fn finish_prefix_search(
        &self,
        searched: anyhow::Result<PrefixDecision>,
    ) -> anyhow::Result<ExitStatus> {
        let decision = match searched {
            Ok(decision) => decision,
            Err(error) => {
                let verdict = error.downcast::<AnalyzeVerdict>()?;
                let verdict = self.with_timing_tried(verdict, |timing, continuation| {
                    self.try_alternative_timing(timing, continuation)
                });
                return self.write_verdict_and_exit(&verdict);
            }
        };
        let report = self.phase6_record_prefix_outputs(decision)?;
        self.write_report_and_exit(report)
    }

    /// `verdict`, reached by trials that all kept the recording's timing
    /// settings ([`Self::continuation_timing`]), with what one more trial
    /// shows about them: `try_alternative` runs the empty prefix under their
    /// alternatives. A recording given with `--run1-preemptions` fixes the
    /// trials' settings, so that trial is not run and the verdict says a new
    /// failing run can tell.
    pub(super) fn with_timing_tried(
        &self,
        verdict: AnalyzeVerdict,
        try_alternative: impl FnOnce(&[TimingSetting], MaybeTimeslice) -> AlternativeTiming,
    ) -> AnalyzeVerdict {
        let timing = self.continuation_timing();
        if timing.is_empty() {
            return verdict;
        }
        let tried = if self.run1_preemptions.is_some() {
            AlternativeTiming::Untried {
                why: "the failing run is a recording (--run1-preemptions), which every trial \
                      replays under the run arguments it was made with, so analyze runs no trial \
                      under others (a record stamped with one --pipe-wake-latency is refused \
                      under another)"
                    .to_owned(),
            }
        } else {
            try_alternative(&timing, verdict.continuation())
        };
        verdict.with_timing(&timing, tried)
    }

    /// Run the empty prefix, continued without chaos at `continuation` as
    /// the search's trials were, with the alternatives of `timing` in place
    /// of the settings: one deterministic trial, outside the search, that
    /// shows whether those settings make the scheduler alone meet the
    /// target.
    fn try_alternative_timing(
        &self,
        timing: &[TimingSetting],
        continuation: MaybeTimeslice,
    ) -> AlternativeTiming {
        self.try_alternative_timing_with(timing, |alternative, runname| {
            let empty = PreemptionRecord::from_sched_events(Vec::new());
            alternative
                .prefix_trial(runname, &empty, 0, continuation)
                .and_then(|mut run| run.launch().map(|()| run.is_a_match()))
        })
    }

    /// [`Self::try_alternative_timing`], with `launch` running the trial
    /// (`runname`) on the options it is given, these options under the
    /// alternatives, and saying whether it met the target: how it ended
    /// decides the cause. A trial that missed shows the settings cause the
    /// outcome; one that met the target shows they do not; one that did not
    /// finish (a bound or a refusal: its launch's error) or could not run
    /// shows nothing, and the verdict says it was not tried and why: the
    /// error and the class `hermit run` reports for it.
    fn try_alternative_timing_with(
        &self,
        timing: &[TimingSetting],
        launch: impl FnOnce(&AnalyzeOpts, &str) -> anyhow::Result<bool>,
    ) -> AlternativeTiming {
        let runname = "prefix_alternative_timing";
        let trial = format!("{runname}.repro");
        let mut alternative = self.clone();
        for setting in timing {
            alternative.run_arg = without_option(&alternative.run_arg, setting.drops);
            alternative.run_args = without_option(&alternative.run_args, setting.drops);
            alternative.run_arg.extend(setting.adds.clone());
        }
        eprintln!(
            ":: Trying the empty prefix with {} instead of {}",
            timing
                .iter()
                .map(|t| t.alternative.as_str())
                .collect::<Vec<_>>()
                .join(" and "),
            timing
                .iter()
                .map(|t| t.option.as_str())
                .collect::<Vec<_>>()
                .join(" and ")
        );
        match launch(&alternative, runname) {
            Ok(false) => AlternativeTiming::Missed { trial },
            Ok(true) => AlternativeTiming::Met { trial },
            // A trial that did not complete has no outcome. The verdict says
            // why it was not tried, with the trial's error and the class
            // `hermit run` reports for it, and takes nothing else from it.
            Err(error) => {
                let ended = if error.downcast_ref::<RunTimeoutMarker>().is_some()
                    || error
                        .downcast_ref::<crate::app::container::LogCapExceeded>()
                        .is_some()
                {
                    "was stopped by its bound"
                } else if error
                    .downcast_ref::<crate::app::container::PolicyRefusal>()
                    .is_some()
                {
                    "was refused by Hermit"
                } else {
                    "failed"
                };
                AlternativeTiming::Untried {
                    why: format!(
                        "the trial with them ({trial} in the workspace) {ended}: {error:#} ({})",
                        crate::app::classify_failure(&error)
                    ),
                }
            }
        }
    }

    /// What follows a first run that missed the target: `--search` (`search`),
    /// or the end of the analysis, its input not giving it a target run.
    pub(super) fn after_a_first_run_that_missed(
        &self,
        search: impl FnOnce() -> anyhow::Result<RunData>,
    ) -> anyhow::Result<RunData> {
        if self.search {
            eprintln!(
                ":: {}",
                "First run did not match target criteria; now searching for a matching run..."
                    .red()
                    .bold()
            );
            search()
        } else {
            Err(AnalyzePrecondition::target_not_reproduced(
                "FAILED. The run did not match the target criteria. Try --search.",
            )
            .into())
        }
    }

    /// Report `verdict`, a completed analysis that names no event: print it
    /// as analyze prints any report, write it to `--report-file`, if given,
    /// and return the exit status of a successful analysis, with the class
    /// line on stderr.
    pub(super) fn write_verdict_and_exit(
        &self,
        verdict: &AnalyzeVerdict,
    ) -> anyhow::Result<ExitStatus> {
        println!(
            "\n------------------------------ hermit analyze report ------------------------------"
        );
        if let Some(warning) = &self.branch_counter_warning {
            println!("{warning}");
        }
        println!("{verdict}");
        self.write_report_file(&Report {
            verdict: verdict.verdict(),
            verdict_reason: Some(verdict.reason().clone()),
            header: verdict.to_string(),
            additional_context: String::new(),
            baseline_run: false,
            critical_event1: None,
            critical_event2: None,
            branch_counter_warning: self.branch_counter_warning.clone(),
            deciding_event: None,
            racing_accesses: None,
            partial: None,
        });
        eprintln!("{}", verdict.class_line());
        self.success_status()
    }

    /// Write `report` to `--report-file`, if given, and return the exit status
    /// of a successful analysis.
    fn write_report_and_exit(&self, report: Report) -> anyhow::Result<ExitStatus> {
        self.write_report_file(&report);
        self.success_status()
    }

    /// Write `report` to `--report-file`, if given.
    fn write_report_file(&self, report: &Report) {
        if let Some(path) = &self.report_file {
            let txt = serde_json::to_string(report).unwrap();
            std::fs::write(path, txt).expect("Unable to write report file");
            eprintln!(
                ":: {}\n {}",
                "Final analysis report written to:".green().bold(),
                path.display()
            );
        }
    }

    /// The exit status of a successful analysis: 0, or `--success-exit-code`.
    fn success_status(&self) -> anyhow::Result<ExitStatus> {
        self.success_exit_code
            .map_or(Ok(ExitStatus::SUCCESS), |exit_code| {
                Ok(ExitStatus::Exited(exit_code))
            })
    }

    /// This extra run, to record the schedule, thus converting Preemptions to a full Schedule
    /// would be unnecessary if we recorded that each time as we minimize.
    ///
    /// Argument: the last on-target run that was preemption based.
    fn save_final_target_sched_events(&mut self, mut last_run: RunData) -> anyhow::Result<RunData> {
        last_run.require_complete_output()?;
        let pr = last_run.preempts_out();
        if pr.contains_schedevents() {
            let path = last_run.preempts_path_out();
            // This run already has sched events recorded... no extra run necessary.
            yellow_msg(&format!(
                "Using the last run as the target endpoint ({} contains sched events)",
                path.file_name().unwrap().to_string_lossy()
            ));
            self.record_endpoint(&last_run);
            Ok(last_run)
        } else {
            // Verify that the new preemption record does in fact now cause a matching execution,
            // and rerecord during this verification with full recording that include sched events
            self.progress.phase(Phase::TargetSchedule);
            yellow_msg(
                "Verify target endpoint preemption record causes criteria to hold and record sched events",
            );
            let runname = "verify_target_endpoint";
            let newrun = RunData::new(self, runname.to_string(), last_run.runopts.clone());
            let mut newrun = self
                .replaying_the_target_record(newrun, last_run.preempts_path_out().to_path_buf())
                .with_schedule_recording();
            newrun.launch()?;
            self.record_endpoint(&newrun);
            eprintln!("    {}", newrun.to_repro());
            if !newrun.is_a_match() {
                return Err(AnalyzePrecondition::target_not_reproduced(
                    "Final preemption record still does not match target criteria",
                )
                .into());
            }
            Ok(newrun)
        }
    }

    // Returns the record, with one knockout, if it still satisfies the criteria that we want it not to.
    fn save_nearby_non_matching_sched_events(
        &self,
        runname: &str,
        non_matching_preempts: &PreemptionRecord,
    ) -> anyhow::Result<(bool, RunData)> {
        // Given preemptions that hermit analyze has determined are critical to match the criteria
        // (most commonly, a failing execution), removing the last critical preemption
        // ([`knock_out_latest`]) should cause the minimal execution change to now no longer match
        // the criteria (most commonly, an execution that now passes).

        // Validate the preemption record
        if let Err(e) = non_matching_preempts.validate() {
            bail!(
                "Hermit analyzer produced corrupt nearby non-matching preemption record, cannot proceed.\n\
                Error: {}\n\n\
                Corrupt record: {}",
                e,
                non_matching_preempts,
            );
        }

        let mut newrun = RunData::new_baseline(self, runname.to_string())?
            .with_preempts_in(non_matching_preempts.clone())
            .with_schedule_recording();

        // Verify that the new preemption record does in fact now cause a non-matching execution,
        // and rerecord during this verification with full recording that include sched events
        yellow_msg(
            "Verify preemption record *without* latest critical preempt causes criteria non-match. Also record sched events.",
        );
        newrun.launch()?;
        eprintln!("    {}", newrun.to_repro());
        if newrun.is_a_match() {
            eprintln!(
                "{}",
                ":: New preemption record still matches criteria! Attempting further knockouts.."
                    .red()
                    .bold(),
            );
            Ok((true, newrun))
        } else {
            Ok((false, newrun))
        }
    }

    /// Search for a target run. Return the run when found.
    fn do_search(&self) -> Result<RunData, Error> {
        self.search_rounds(|round, sched_seed| self.launch_search(round, sched_seed))
    }

    /// The `--search` loop: one chaos trial per round, each with the next
    /// schedule seed from the search RNG, until a trial matches. A trial that
    /// cannot finish (for example, one that `--max-log-bytes` ended) ends the
    /// search with its error unchanged, so main still reports it by its class.
    fn search_rounds(
        &self,
        mut launch: impl FnMut(u64, u64) -> Result<Option<RunData>, Error>,
    ) -> Result<RunData, Error> {
        let search_seed = match self.analyze_seed {
            Some(seed) if !self.analyze_seed_drawn => seed,
            drawn => {
                let seed = drawn.unwrap_or_else(rand::random);
                yellow_msg(&format!(
                    "WARNING: performing --search with system randomness, use --analyze-seed={} to repro.",
                    seed
                ));
                seed
            }
        };
        yellow_msg(&format!("Failure search using RNG seed {}", search_seed));
        let mut rng = Pcg64Mcg::seed_from_u64(search_seed);

        let mut round = 0;
        loop {
            let sched_seed = rng.random();
            if let Some(mut rundat) = launch(round, sched_seed)? {
                if self.verbose {
                    let preempts = rundat.preempts_path_out();
                    let init_schedule: PreemptionRecord =
                        PreemptionReader::new(preempts).load_all();
                    eprintln!(
                        ":: {}:\nSchedule:\n {}",
                        "Search successfully found a failing run with schedule:"
                            .green()
                            .bold(),
                        truncated(
                            1000,
                            serde_json::to_string(&init_schedule.clone_preemptions_only()).unwrap()
                        ),
                    );
                }
                return Ok(rundat);
            }
            round += 1;
        }
    }

    /// Does a finished trial meet the criteria? A trial that ended with a
    /// scheduler terminal outcome has no guest status to judge (its 121 or 124
    /// is Hermit's), so it is counted neither on nor off target: the trial
    /// fails with the outcome's own class line and status. A deadlock under
    /// Hermit's model may be a gap in Hermit's model rather than the guest's
    /// behaviour; a virtual timeout is a bound Hermit imposed on a guest that
    /// had not finished, and a model gap (a missed wake turned into a
    /// spin-poll) can be what ran the clock past it.
    pub fn trial_matches(
        &self,
        out: &Output,
        terminal_outcome: Option<detcore::TerminalOutcome>,
    ) -> anyhow::Result<bool> {
        match terminal_outcome {
            Some(outcome @ detcore::TerminalOutcome::GuestDeadlock) => Err(Error::new(
                crate::app::container::SchedulerOutcome(outcome, None),
            )
            .context(
                "an analyze trial ended on a deadlock under Hermit's model, which is \
                     neither on nor off target",
            )),
            Some(outcome @ detcore::TerminalOutcome::VirtualTimeout { .. }) => Err(Error::new(
                crate::app::container::SchedulerOutcome(outcome, None),
            )
            .context(
                "an analyze trial was stopped by --virtual-timeout, which is neither on \
                     nor off target",
            )),
            None => Ok(self.output_matches(out)),
        }
    }

    /// Does the run meet the criteria we are looking for (e.g. a particular error message).
    /// With `--verbose`, says which criteria it misses.
    pub fn output_matches(&self, out: &Output) -> bool {
        let misses = self.criteria_misses(out);
        if self.verbose {
            for miss in &misses {
                eprintln!("{miss}");
            }
        }
        misses.is_empty()
    }

    /// The target criteria `out` does not meet. (`RunData::launch` prints
    /// the guest's output under `--verbose`.)
    fn criteria_misses(&self, out: &Output) -> Vec<String> {
        let mut misses = Vec::new();
        for (stream, pattern, text) in [
            ("stdout", &self.target_stdout, &out.stdout),
            ("stderr", &self.target_stderr, &out.stderr),
        ] {
            if let Some(pattern) = pattern
                && !pattern.is_match(&String::from_utf8_lossy(text))
            {
                misses.push(format!("Mismatch for {stream} pattern {pattern}"));
            }
        }
        if !self.target_exit_code.is_match(out.status) {
            misses.push(format!(
                "  Exit code {} is not what we're looking for.",
                super::types::run_exit_code(out.status)
            ));
        }
        misses
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser as _;

    use super::*;
    use crate::app::container::LogCapExceeded;
    use crate::app::container::PolicyRefusal;

    #[test]
    fn preemption_file_comparison_preserves_its_original_non_chosen_domain() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.json");
        let second = directory.path().join("second.json");
        let plain = PreemptionRecord::default().with_pipe_wake_latency(Some(3));
        let mut future = serde_json::to_value(&plain).unwrap();
        future["reserved_input"] = serde_json::json!({"future": [null, 17]});
        let opaque: PreemptionRecord = serde_json::from_value(future).unwrap();
        assert_ne!(
            plain, opaque,
            "full data equality must retain the new metadata"
        );
        plain.write_to_disk(&first).unwrap();
        opaque.write_to_disk(&second).unwrap();
        assert!(preempt_files_equal(&first, &second));
        assert!(preempt_files_equal(&second, &first));
        opaque
            .clone()
            .with_pipe_wake_latency(Some(4))
            .write_to_disk(&second)
            .unwrap();
        assert!(
            !preempt_files_equal(&first, &second),
            "an original metadata mismatch still fails"
        );

        let ids = detcore::GuestIds::Chosen {
            base: 5000,
            refuse_host_ids: true,
        };
        let mut value = serde_json::to_value(plain.with_guest_ids(ids)).unwrap();
        value["reserved_input"] = serde_json::json!({
            "contract": "sealed-private-input-v1", "base": "0x71010000",
            "abi": "x86_64", "page_bytes": 4096
        });
        let qualified: PreemptionRecord = serde_json::from_value(value.clone()).unwrap();
        qualified.write_to_disk(&first).unwrap();
        qualified.write_to_disk(&second).unwrap();
        assert!(preempt_files_equal(&first, &second));
        value["reserved_input"]["abi"] = serde_json::json!("aarch64");
        serde_json::from_value::<PreemptionRecord>(value)
            .unwrap()
            .write_to_disk(&second)
            .unwrap();
        assert!(
            !preempt_files_equal(&first, &second),
            "Chosen layouts remain strict"
        );
        opaque.with_guest_ids(ids).write_to_disk(&second).unwrap();
        assert!(
            !preempt_files_equal(&first, &second),
            "Chosen unknown metadata remains inadmissible"
        );
    }

    /// A stack-trace replay certifies the decision only when it observes the
    /// outcome the search did: all four (expected, observed) pairs, for one
    /// replay and for either of the default search's two, as main's final
    /// replays required. Both callers, the default search's report and the
    /// timing decision, check their replays through this helper.
    #[test]
    fn stack_trace_replays_must_repeat_the_searchs_outcomes() {
        for expected in [false, true] {
            for observed in [false, true] {
                let result = require_repeated_outcomes(&[("final", expected, observed)], "final");
                if expected == observed {
                    result.expect("a replay that repeats its outcome is valid");
                } else {
                    let error = result
                        .expect_err("a contradictory final replay cannot certify a candidate")
                        .to_string();
                    assert!(error.contains("observed the opposite"), "{error}");
                    assert!(error.contains("did not repeat"), "{error}");
                    let searched = if expected { "met" } else { "missed" };
                    assert!(
                        error.contains(&format!("which {searched} the target")),
                        "{error}"
                    );
                }
            }
        }
        // The default search's pair: the passing replay must miss, the
        // failing one meet. Either contradiction ends the analysis.
        for (baseline, target) in [(false, true), (true, true), (false, false), (true, false)] {
            let result = require_repeated_outcomes(
                &[("final_passing", false, baseline), ("final", true, target)],
                "final_passing and final",
            );
            assert_eq!(result.is_ok(), (baseline, target) == (false, true));
        }
    }

    /// The default search's report ends the analysis when either stack-trace
    /// replay observes the opposite of the search's outcome: a replay of the
    /// passing schedule that meets the target, or one of the failing schedule
    /// that misses it. The replays run through the report's own path
    /// ([`AnalyzeOpts::phase6_record_outputs`]), with a launch that models
    /// each completed outcome.
    #[test]
    fn the_default_search_report_ends_when_a_replay_contradicts_the_search() {
        for (baseline_met, target_met, contradicted) in [
            (true, true, "final_baseline_for_stacktraces"),
            (false, false, "final_target_for_stacktraces"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
            options.tmp_dir = Some(dir.path().to_path_buf());
            let error = options
                .phase6_record_outputs_with(critical(&[1, 2, 1, 2], 2), &[], None, |run| {
                    let met = if run.name() == "final_target_for_stacktraces" {
                        target_met
                    } else {
                        baseline_met
                    };
                    run.complete_for_test(met, &[])
                })
                .expect_err("a contradicting replay cannot certify the race")
                .to_string();
            assert!(
                error.contains(&format!("{contradicted} observed the opposite")),
                "{error}"
            );
        }
    }

    /// The timing decision's report ends the analysis when a stack-trace
    /// replay of either continuation observes the opposite of its outcome:
    /// the continuation without the event that meets the target, or the one
    /// with it that misses. The replays run through the timing decision's
    /// own path ([`AnalyzeOpts::report_timing_decision`]).
    #[test]
    fn the_timing_decision_ends_when_a_replay_contradicts_the_search() {
        let tid = detcore::types::DetTid::from_raw;
        let events = |tids: &[i32]| -> Vec<SchedEvent> {
            tids.iter()
                .map(|&t| SchedEvent::branches(tid(t), 1))
                .collect()
        };
        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        let schedule = PreemptionRecord::from_sched_events(events(&[1, 2, 1, 2]));
        // Without event #1, thread 2 runs one event there; with it, two.
        let continued = events(&[1, 2, 1]);
        for (next_target_met, baseline_met, contradicted) in [
            (true, true, Some("final_baseline_next_for_stacktraces")),
            (false, false, Some("final_target_next_for_stacktraces")),
            (true, false, None),
        ] {
            let result = options.report_timing_decision_with(
                &schedule,
                1,
                None,
                (true, &None),
                (
                    &continued,
                    Path::new("final_baseline_schedule.preempts"),
                    &mut None,
                ),
                (
                    |_, len| {
                        assert_eq!(len, 2);
                        Ok((
                            CompletedScheduleTrial {
                                target_met: true,
                                schedule: events(&[1, 2, 2, 1]),
                            },
                            PathBuf::from("final_target_schedule.preempts"),
                            None,
                        ))
                    },
                    |runname, _, _, _| match runname {
                        "final_target_next_for_stacktraces" => Ok((next_target_met, None)),
                        "final_baseline_next_for_stacktraces" => Ok((baseline_met, None)),
                        other => panic!("unexpected replay {other}"),
                    },
                ),
            );
            match contradicted {
                Some(replay) => {
                    let error = result
                        .expect_err("a contradicting replay cannot certify the decision")
                        .to_string();
                    assert!(
                        error.contains(&format!("{replay} observed the opposite")),
                        "{error}"
                    );
                }
                None => assert!(result.unwrap().is_some()),
            }
        }
    }

    fn timing_report_stack(thread: i32, ip: u64) -> PrettyBacktrace {
        serde_json::from_value(serde_json::json!({
            "thread_id": thread,
            "thread_name": null,
            "frames": [{
                "frame": { "ip": ip, "is_signal": false },
                "symbol": null,
                "locations": []
            }]
        }))
        .unwrap()
    }

    /// Equal next-thread stacks take the slice-end report path. Every replay
    /// on that path must repeat its searched outcome, even without a stack.
    #[test]
    fn timing_reports_require_both_slice_end_replays_to_repeat_the_search() {
        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        let with = events(&[5, 3, 3, 3, 7, 5]);
        let without = events(&[5, 3, 3, 5, 7]);
        let record = PreemptionRecord::from_sched_events(with.clone());
        let deciding = Some(timing_report_stack(3, 0x20));
        for (target_met, baseline_met, captured, contradicted) in [
            (true, false, true, None),
            (
                false,
                false,
                true,
                Some("final_target_slice_end_for_stacktraces"),
            ),
            (
                true,
                true,
                true,
                Some("final_baseline_slice_end_for_stacktraces"),
            ),
            (
                false,
                true,
                true,
                Some("final_target_slice_end_for_stacktraces"),
            ),
            (
                false,
                false,
                false,
                Some("final_target_slice_end_for_stacktraces"),
            ),
            (
                true,
                true,
                false,
                Some("final_baseline_slice_end_for_stacktraces"),
            ),
            (true, false, false, None),
        ] {
            let calls = std::cell::RefCell::new(Vec::new());
            let result = options.report_timing_decision_with(
                &record,
                1,
                NonZeroU64::new(200_000_000),
                (true, &deciding),
                (
                    &without,
                    Path::new("final_baseline_schedule.preempts"),
                    &mut None,
                ),
                (
                    |seen, len| {
                        assert_eq!(seen, &record);
                        assert_eq!(len, 2);
                        Ok((
                            CompletedScheduleTrial {
                                target_met: true,
                                schedule: with.clone(),
                            },
                            PathBuf::from("final_target_schedule.preempts"),
                            None,
                        ))
                    },
                    |runname, variant, len, position| {
                        calls.borrow_mut().push(runname.to_owned());
                        let (expected_schedule, expected_position, met, stack) = match runname {
                            "final_target_next_for_stacktraces" => {
                                (&with, 4, true, Some(timing_report_stack(7, 0x10)))
                            }
                            "final_baseline_next_for_stacktraces" => {
                                (&without, 3, false, Some(timing_report_stack(5, 0x10)))
                            }
                            "final_target_slice_end_for_stacktraces" => (
                                &with,
                                3,
                                target_met,
                                captured.then(|| timing_report_stack(3, 0x30)),
                            ),
                            "final_baseline_slice_end_for_stacktraces" => (
                                &without,
                                2,
                                baseline_met,
                                captured.then(|| timing_report_stack(3, 0x40)),
                            ),
                            other => panic!("unexpected replay {other}"),
                        };
                        assert_eq!(variant.schedevents(), expected_schedule);
                        assert_eq!(position, expected_position);
                        assert_eq!(len, expected_position + 1);
                        Ok((met, stack))
                    },
                ),
            );
            match contradicted {
                Some(replay) => {
                    let error = result
                        .expect_err("a contradictory slice-end replay cannot certify the decision")
                        .to_string();
                    assert!(
                        error.contains(&format!("{replay} observed the opposite")),
                        "{error}"
                    );
                    assert!(
                        error.contains("no opposite-outcome pair was established"),
                        "{error}"
                    );
                    assert!(calls.borrow().iter().any(|name| name == replay));
                }
                None => {
                    let report = result
                        .unwrap()
                        .expect("a repeated pair certifies the decision");
                    assert_eq!(calls.borrow().len(), 4);
                    if captured {
                        assert_eq!(report.critical_event1.as_ref().unwrap().event_index, 3);
                        assert_eq!(report.critical_event2.as_ref().unwrap().event_index, 2);
                        assert!(same_frames(
                            report
                                .critical_event1
                                .as_ref()
                                .unwrap()
                                .stack
                                .as_ref()
                                .unwrap(),
                            &timing_report_stack(3, 0x30)
                        ));
                        assert!(same_frames(
                            report
                                .critical_event2
                                .as_ref()
                                .unwrap()
                                .stack
                                .as_ref()
                                .unwrap(),
                            &timing_report_stack(3, 0x40)
                        ));
                    } else {
                        assert_eq!(report.critical_event1.as_ref().unwrap().event_index, 4);
                        assert_eq!(report.critical_event2.as_ref().unwrap().event_index, 3);
                    }
                }
            }
        }
    }

    /// A one-event slice still belongs to its own continuation. Capture both
    /// endpoints and retain the separately labelled original deciding stack.
    #[test]
    fn timing_reports_capture_single_event_slices_from_their_own_records() {
        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        for target_is_short in [false, true] {
            let (with, without, ends) = if target_is_short {
                (events(&[5, 3, 7, 5]), events(&[5, 3, 3, 5, 7]), [1, 2])
            } else {
                (events(&[5, 3, 3, 3, 7, 5]), events(&[5, 3, 5, 7]), [3, 1])
            };
            let record = PreemptionRecord::from_sched_events(with.clone());
            let deciding = Some(timing_report_stack(3, 0x20));
            let calls = std::cell::RefCell::new(Vec::new());
            let report = options
                .report_timing_decision_with(
                    &record,
                    1,
                    NonZeroU64::new(200_000_000),
                    (true, &deciding),
                    (
                        &without,
                        Path::new("final_baseline_schedule.preempts"),
                        &mut None,
                    ),
                    (
                        |seen, len| {
                            assert_eq!(seen, &record);
                            assert_eq!(len, 2);
                            Ok((
                                CompletedScheduleTrial {
                                    target_met: true,
                                    schedule: with.clone(),
                                },
                                PathBuf::from("final_target_schedule.preempts"),
                                None,
                            ))
                        },
                        |runname, variant, len, position| {
                            calls.borrow_mut().push(runname.to_owned());
                            let (expected, end, met, stack) = match runname {
                                "final_target_next_for_stacktraces" => {
                                    (&with, ends[0] + 1, true, timing_report_stack(7, 0x10))
                                }
                                "final_baseline_next_for_stacktraces" => {
                                    (&without, ends[1] + 1, false, timing_report_stack(5, 0x10))
                                }
                                "final_target_slice_end_for_stacktraces" => (
                                    &with,
                                    ends[0],
                                    true,
                                    timing_report_stack(
                                        3,
                                        if target_is_short { 0x20 } else { 0x30 },
                                    ),
                                ),
                                "final_baseline_slice_end_for_stacktraces" => {
                                    (&without, ends[1], false, timing_report_stack(3, 0x40))
                                }
                                other => panic!("unexpected replay {other}"),
                            };
                            assert_eq!(variant.schedevents(), expected);
                            assert_eq!((len, position), (end + 1, end));
                            Ok((met, Some(stack)))
                        },
                    ),
                )
                .unwrap()
                .expect("each continuation certifies its own endpoint");
            assert_eq!(
                *calls.borrow(),
                [
                    "final_target_next_for_stacktraces",
                    "final_baseline_next_for_stacktraces",
                    "final_target_slice_end_for_stacktraces",
                    "final_baseline_slice_end_for_stacktraces",
                ],
                "two next-thread and two slice-end replays"
            );
            assert_eq!(
                report.critical_event1.as_ref().unwrap().event_index,
                ends[0]
            );
            assert_eq!(
                report.critical_event2.as_ref().unwrap().event_index,
                ends[1]
            );
            assert_eq!(
                report.critical_event1.as_ref().unwrap().stack,
                Some(timing_report_stack(
                    3,
                    if target_is_short { 0x20 } else { 0x30 }
                ))
            );
            assert_eq!(
                report.critical_event2.as_ref().unwrap().stack,
                Some(timing_report_stack(3, 0x40))
            );
            assert_eq!(report.deciding_event.unwrap().stack, deciding);
        }
    }

    /// Completed, admitted checkpoint-free records can have one-event slices
    /// at the same index but different operation batches. The target can also
    /// realize a different count than the original deciding event. Model the
    /// completed producer through the real file reader, not a native guest.
    fn single_event_timing_report_for_test(
        target_count: u32,
        target_met: bool,
        baseline_met: bool,
        captured: bool,
    ) -> (anyhow::Result<Option<Report>>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.tmp_dir = Some(dir.path().to_path_buf());
        let source =
            PreemptionRecord::from_sched_events(branch_events(&[(5, 1), (3, 100), (7, 1), (5, 1)]));
        source.validate().unwrap();
        let with = branch_events(&[(5, 1), (3, target_count), (7, 1), (5, 1)]);
        let without = branch_events(&[(5, 1), (3, 1), (7, 1), (5, 1)]);
        let (baseline, baseline_path) = recorded_continuation_for_test(
            &options,
            "single_event_baseline",
            &source,
            1,
            false,
            &without,
        );
        assert!(!baseline.target_met);
        let calls = std::cell::RefCell::new(Vec::new());
        let deciding = Some(timing_report_stack(3, 0x20));
        let result = options.report_timing_decision_with(
            &source,
            1,
            None,
            (true, &deciding),
            (&baseline.schedule, &baseline_path, &mut None),
            (
                |seen, len| {
                    assert_eq!(seen, &source);
                    assert_eq!(len, 2);
                    let (completed, path) = recorded_continuation_for_test(
                        &options,
                        "single_event_target",
                        seen,
                        len,
                        true,
                        &with,
                    );
                    Ok((completed, path, None))
                },
                |runname, variant, len, position| {
                    calls.borrow_mut().push(runname.to_owned());
                    let (expected, prefix_len, end, met, stack) = match runname {
                        "final_target_next_for_stacktraces" => {
                            (&with, 2, 2, true, Some(timing_report_stack(7, 0x10)))
                        }
                        "final_baseline_next_for_stacktraces" => {
                            (&without, 1, 2, false, Some(timing_report_stack(7, 0x10)))
                        }
                        "final_target_slice_end_for_stacktraces" => (
                            &with,
                            2,
                            1,
                            target_met,
                            captured.then(|| {
                                timing_report_stack(
                                    3,
                                    if target_count == 100 { 0x20 } else { 0x30 },
                                )
                            }),
                        ),
                        "final_baseline_slice_end_for_stacktraces" => (
                            &without,
                            1,
                            1,
                            baseline_met,
                            captured.then(|| timing_report_stack(3, 0x40)),
                        ),
                        other => panic!("unexpected replay {other}"),
                    };
                    variant.validate().unwrap();
                    assert_eq!(variant.schedevents(), expected);
                    assert_prefix_metadata(variant, &source, prefix_len);
                    assert_eq!((len, position), (end + 1, end));
                    Ok((met, stack))
                },
            ),
        );
        let retained = PreemptionReader::try_new(&baseline_path)
            .unwrap()
            .into_inner();
        assert_eq!(retained.schedevents(), &without);
        (result, calls.into_inner())
    }

    #[test]
    fn one_event_timing_slices_report_their_own_dynamic_endpoints() {
        for target_count in [100, 101] {
            let (result, calls) =
                single_event_timing_report_for_test(target_count, true, false, true);
            let report = result
                .unwrap()
                .expect("opposite completed outcomes certify the report");
            assert_eq!(
                report.critical_event2.as_ref().unwrap().stack,
                Some(timing_report_stack(3, 0x40)),
                "the one-branch baseline endpoint must not use the target deciding stack"
            );
            assert_eq!(
                report.critical_event1.as_ref().unwrap().stack,
                Some(timing_report_stack(
                    3,
                    if target_count == 100 { 0x20 } else { 0x30 }
                )),
                "the realized target endpoint must come from its own continued record"
            );
            assert_eq!(
                (
                    report.critical_event1.as_ref().unwrap().event_index,
                    report.critical_event2.as_ref().unwrap().event_index
                ),
                (1, 1)
            );
            let deciding = report.deciding_event.unwrap();
            assert_eq!(deciding.event_index, 1);
            assert_eq!(deciding.stack, Some(timing_report_stack(3, 0x20)));
            assert!(
                report.header.contains(&format!(
                    "runs 1 events ({target_count} retired conditional branches)"
                )),
                "{}",
                report.header
            );
            assert!(
                report
                    .header
                    .contains("runs 1 events (1 retired conditional branches)"),
                "{}",
                report.header
            );
            assert!(
                !report.header.contains("same stack at both events"),
                "{}",
                report.header
            );
            assert_eq!(
                calls,
                [
                    "final_target_next_for_stacktraces",
                    "final_baseline_next_for_stacktraces",
                    "final_target_slice_end_for_stacktraces",
                    "final_baseline_slice_end_for_stacktraces",
                ]
            );
        }
    }

    #[test]
    fn one_event_timing_slice_replays_must_repeat_their_own_outcomes() {
        for (target_met, baseline_met, contradicted, expected_calls) in [
            (true, true, "final_baseline_slice_end_for_stacktraces", 4),
            (false, false, "final_target_slice_end_for_stacktraces", 3),
        ] {
            for captured in [true, false] {
                let (result, calls) =
                    single_event_timing_report_for_test(100, target_met, baseline_met, captured);
                let error = result
                    .expect_err(
                        "a contradictory one-event slice replay cannot certify the decision",
                    )
                    .to_string();
                assert!(
                    error.contains(&format!("{contradicted} observed the opposite")),
                    "{error}"
                );
                assert!(
                    error.contains("no opposite-outcome pair was established"),
                    "{error}"
                );
                assert_eq!(calls.len(), expected_calls);
                assert_eq!(calls.last().unwrap(), contradicted);
            }
        }
        let (result, calls) = single_event_timing_report_for_test(100, true, false, false);
        let report = result
            .unwrap()
            .expect("missing stacks do not invent a contradictory outcome");
        assert_eq!(calls.len(), 4);
        assert_eq!(
            (
                report.critical_event1.as_ref().unwrap().event_index,
                report.critical_event2.as_ref().unwrap().event_index
            ),
            (2, 2)
        );
        assert_eq!(
            report.critical_event1.as_ref().unwrap().stack,
            Some(timing_report_stack(7, 0x10))
        );
        assert_eq!(
            report.critical_event2.as_ref().unwrap().stack,
            Some(timing_report_stack(7, 0x10))
        );
    }

    /// The timing report creates another prefix continuation after the
    /// search. Its real run configuration must retain the selected maximum
    /// through launch validation instead of restoring range/seed defaults.
    #[test]
    fn timing_report_continuations_keep_the_selected_maximum_at_validation() {
        let chosen = NonZeroU64::new(500_000_000);
        for (selection, recorded) in [
            (&["--max-timeslice=4321"][..], Some(4321)),
            (&["--chaos-timeslice-range=1000..5000000"][..], None),
            (&["--chaos-seeded-timeslice"][..], None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut args = vec!["analyze", "--prefix-search", "--", "--chaos", "--seed=7"];
            args.extend_from_slice(selection);
            args.push("/bin/true");
            let mut options = AnalyzeOpts::try_parse_from(args).unwrap();
            options.tmp_dir = Some(dir.path().to_path_buf());
            let with = events(&[5, 3, 3, 3, 7, 5]);
            let without = events(&[5, 3, 3, 5, 7]);
            let record =
                PreemptionRecord::from_sched_events(with.clone()).with_chaos_timeslice(recorded);
            let report = options
                .report_timing_decision_with(
                    &record,
                    1,
                    chosen,
                    (true, &None),
                    (
                        &without,
                        Path::new("final_baseline_schedule.preempts"),
                        &mut None,
                    ),
                    (
                        |target, len| {
                            options.prefix_continuation(
                                "final_target_schedule",
                                target,
                                len,
                                chosen,
                                None,
                                |run| {
                                    let written = PreemptionReader::try_new(run.sched_path_in())?
                                        .into_inner();
                                    for _ in 0..2 {
                                        run.runopts.validate_args_with_perf_support(true)?;
                                        assert_eq!(
                                            run.runopts.det_opts.det_config.max_timeslice,
                                            chosen
                                        );
                                        assert!(!run.runopts.det_opts.det_config.chaos);
                                    }
                                    assert_eq!(
                                        written.chaos_timeslice(),
                                        chosen.map(NonZeroU64::get)
                                    );
                                    run.complete_for_test(true, &with)?;
                                    Ok(true)
                                },
                            )
                        },
                        |runname, _, _, _| match runname {
                            "final_target_next_for_stacktraces" => Ok((true, None)),
                            "final_baseline_next_for_stacktraces" => Ok((false, None)),
                            other => panic!("unexpected replay {other}"),
                        },
                    ),
                )
                .unwrap()
                .expect("the report preserves its tested continuation");
            assert!(
                report.header.contains("500000000 ns timeslice"),
                "{}",
                report.header
            );
            assert_eq!(
                record.chaos_timeslice(),
                recorded,
                "the source record is unchanged"
            );
        }
    }

    /// Capturing both stacks is not proof that the candidate completed. This
    /// drives the stack-trace replay used by production reporting
    /// ([`AnalyzeOpts::replay_for_stacks`]), whose completed outcome the
    /// report then compares with the search's, rather than only the stack
    /// launcher.
    #[test]
    fn a_timed_out_final_replay_cannot_validate_the_expected_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.tmp_dir = Some(dir.path().to_path_buf());
        let stack: PrettyBacktrace = serde_json::from_value(serde_json::json!({
            "thread_id": 3,
            "thread_name": "guest",
            "frames": [{
                "frame": { "ip": 4096, "is_signal": false },
                "symbol": null,
                "locations": []
            }]
        }))
        .unwrap();
        let bytes = serde_json::to_vec(&stack).unwrap();
        // Each of the two replays the report takes, the passing and the
        // failing one.
        for runname in ["unfinished_final_passing", "unfinished_final"] {
            let result = options.replay_for_stacks(
                runname,
                &dir.path().join("candidate.json"),
                &[],
                1,
                None,
                |run| {
                    assert!(!run.has_launched());
                    for extension in ["stack1", "stack2"] {
                        std::fs::write(run.root_path().with_extension(extension), &bytes)?;
                    }
                    Err(Error::new(RunTimeoutMarker))
                },
            );
            let error = result
                .err()
                .expect("captured stacks must not certify an unfinished candidate");
            assert!(
                error.downcast_ref::<RunTimeoutMarker>().is_some(),
                "{error:#}"
            );
            assert!(
                format!("{error:#}").contains("no program outcome was established"),
                "{error:#}"
            );
            for extension in ["stack1", "stack2"] {
                assert_eq!(
                    std::fs::read(dir.path().join(format!("{runname}.{extension}"))).unwrap(),
                    bytes,
                    "retain captured diagnostics"
                );
            }
        }
    }

    /// Exercise analyze's production adapter, not an error supplied directly
    /// to schedule_search: an unfinished midpoint must not replace a completed
    /// passing endpoint or supply the requested trace as an observed trace.
    #[test]
    fn a_timed_out_midpoint_cannot_replace_the_completed_baseline() {
        use detcore::types::DetTid;
        use detcore::types::SyscallPhase;
        use reverie::syscalls::Sysno;

        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        let a = SchedEvent::syscall(DetTid::from_raw(3), Sysno::write, SyscallPhase::Prehook);
        let b = SchedEvent::syscall(DetTid::from_raw(5), Sysno::read, SyscallPhase::Prehook);
        let c = SchedEvent::syscall(DetTid::from_raw(7), Sysno::getpid, SyscallPhase::Prehook);
        let baseline = vec![a.clone(), b.clone(), c.clone()];
        let target = vec![c, b, a];
        let mut trials = 0;
        let result = options.phase5_bisect_traces_with(&target, &baseline, |trial, requested| {
            trials = trial;
            match trial {
                1 => {
                    assert_eq!(requested, baseline);
                    Ok(CompletedScheduleTrial {
                        target_met: false,
                        schedule: baseline.clone(),
                    })
                }
                2 => {
                    assert_eq!(requested, target);
                    Ok(CompletedScheduleTrial {
                        target_met: true,
                        schedule: target.clone(),
                    })
                }
                3 => Err(Error::new(RunTimeoutMarker)),
                _ => bail!("the search launched another trial after the midpoint timed out"),
            }
        });
        let error = result.expect_err("a timed-out midpoint must stop the analysis");
        assert!(
            error.downcast_ref::<RunTimeoutMarker>().is_some(),
            "{error:#}"
        );
        assert_eq!(trials, 3, "no trial may follow the unfinished midpoint");
    }

    /// A refusal after completed endpoint observations must not become a
    /// replacement baseline with a requested trace presented as realized.
    #[test]
    fn a_refused_midpoint_cannot_replace_the_completed_baseline() {
        use detcore::types::DetTid;
        use detcore::types::SyscallPhase;
        use reverie::syscalls::Sysno;

        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        let a = SchedEvent::syscall(DetTid::from_raw(3), Sysno::write, SyscallPhase::Prehook);
        let b = SchedEvent::syscall(DetTid::from_raw(5), Sysno::read, SyscallPhase::Prehook);
        let c = SchedEvent::syscall(DetTid::from_raw(7), Sysno::getpid, SyscallPhase::Prehook);
        let baseline = vec![a.clone(), b.clone(), c.clone()];
        let target = vec![c, b, a];
        for contextual in [false, true] {
            let mut trials = 0;
            let result =
                options.phase5_bisect_traces_with(&target, &baseline, |trial, requested| {
                    trials = trial;
                    match trial {
                        1 => {
                            assert_eq!(requested, baseline);
                            Ok(CompletedScheduleTrial {
                                target_met: false,
                                schedule: baseline.clone(),
                            })
                        }
                        2 => {
                            assert_eq!(requested, target);
                            Ok(CompletedScheduleTrial {
                                target_met: true,
                                schedule: target.clone(),
                            })
                        }
                        3 => Err(if contextual {
                            Error::new(PolicyRefusal)
                                .context("unsupported operation: restart_syscall")
                        } else {
                            Error::new(PolicyRefusal)
                        }),
                        _ => bail!(
                            "the search launched another trial after the midpoint was refused"
                        ),
                    }
                });
            let error = result.expect_err("a refused midpoint cannot supply a completed candidate");
            assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
            assert_eq!(trials, 3, "no trial may follow the refused midpoint");
            if contextual {
                assert!(format!("{error:#}").contains("unsupported operation: restart_syscall"));
            }
        }
    }

    fn stopped_trial(kind: &str) -> Error {
        match kind {
            "timeout" => Error::new(RunTimeoutMarker),
            "refusal" => Error::new(PolicyRefusal),
            "contextual refusal" => Error::new(PolicyRefusal)
                .context("unsupported operation: restart_syscall without an interrupted wait"),
            "log limit" => Error::new(LogCapExceeded),
            _ => unreachable!(),
        }
    }

    fn assert_stopped_trial(error: &Error, kind: &str) {
        assert!(
            match kind {
                "timeout" => error.downcast_ref::<RunTimeoutMarker>().is_some(),
                "refusal" | "contextual refusal" => {
                    error.downcast_ref::<PolicyRefusal>().is_some()
                }
                "log limit" => error.downcast_ref::<LogCapExceeded>().is_some(),
                _ => unreachable!(),
            },
            "{kind}: {error:#}"
        );
    }

    #[test]
    fn bisection_requires_completed_outcomes_and_preserves_trial_errors() {
        use detcore::types::DetTid;
        use detcore::types::SyscallPhase;
        use reverie::syscalls::Sysno;

        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        let a = SchedEvent::syscall(DetTid::from_raw(3), Sysno::write, SyscallPhase::Prehook);
        let b = SchedEvent::syscall(DetTid::from_raw(5), Sysno::read, SyscallPhase::Prehook);
        let baseline = vec![a.clone(), b.clone()];
        let target = vec![b, a];
        // A guest's ordinary exit 122 is an observed outcome, not PolicyRefusal.
        let output = |status| Output {
            status: ExitStatus::Exited(status),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        assert!(!options.output_matches(&output(0)));
        assert!(options.output_matches(&output(122)));
        let completed = options
            .phase5_bisect_traces_with(&target, &baseline, |_, requested| {
                Ok(CompletedScheduleTrial {
                    target_met: options.output_matches(&output(if requested == baseline {
                        0
                    } else {
                        122
                    })),
                    schedule: requested.to_vec(),
                })
            })
            .unwrap();
        assert_eq!(completed.passing_schedule, baseline);
        assert_eq!(completed.failing_schedule, target);

        for kind in ["timeout", "refusal", "contextual refusal", "log limit"] {
            let mut trials = 0;
            let error = options
                .phase5_bisect_traces_with(&target, &baseline, |_, _| {
                    trials += 1;
                    Err(stopped_trial(kind))
                })
                .unwrap_err();
            assert_stopped_trial(&error, kind);
            assert_eq!(trials, 1, "{kind}");
        }
    }

    #[test]
    fn unfinished_prefix_and_stack_trials_keep_the_error_and_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.tmp_dir = Some(dir.path().to_path_buf());
        for kind in ["timeout", "refusal", "contextual refusal", "log limit"] {
            let mut run = RunData::new_baseline(&options, "prefix".to_owned()).unwrap();
            let error = options
                .launch_prefix_trial(&mut run, |_| Err(stopped_trial(kind)))
                .unwrap_err();
            assert_stopped_trial(&error, kind);
            assert!(!run.has_launched());

            let error = options
                .replay_for_stacks("final", Path::new("schedule.json"), &[], 1, None, |run| {
                    std::fs::write(run.root_path().with_extension("stack2"), "retained stack")?;
                    Err(stopped_trial(kind))
                })
                .err()
                .expect("captured stacks cannot establish a completed outcome");
            assert_stopped_trial(&error, kind);
            let message = format!("{error:#}");
            assert!(
                message.contains("no program outcome was established"),
                "{message}"
            );
            assert!(
                message.contains(&dir.path().display().to_string()),
                "{message}"
            );
            if kind == "timeout" {
                assert!(message.contains("larger --timeout"), "{message}");
                let remedy = error.to_string();
                assert!(
                    remedy.contains("for hermit analyze's trial bound, increase --trial-timeout"),
                    "{remedy}"
                );
                assert!(
                    remedy.contains("larger --timeout in the run arguments"),
                    "{remedy}"
                );
                assert!(
                    remedy.contains("The smaller configured bound still applies"),
                    "{remedy}"
                );
            }
            if kind.contains("refusal") {
                assert!(
                    error
                        .to_string()
                        .contains("use a supported operation or configuration before retrying"),
                    "{message}"
                );
                assert!(
                    message.contains("A refusal cannot establish a target or baseline outcome"),
                    "{message}"
                );
            }
            if kind == "contextual refusal" {
                assert!(
                    message.contains("restart_syscall without an interrupted wait"),
                    "{message}"
                );
            }
            assert_eq!(
                std::fs::read_to_string(dir.path().join("final.stack2")).unwrap(),
                "retained stack"
            );
        }
    }

    /// A prefix trial's written schedule keeps the uncapped-slices mark of
    /// the target record it is a prefix of, also under an explicit
    /// `--prefix-search`, which adopts no endpoint mark before its trials
    /// run: writing a trial's record never lowers or drops a mark the record
    /// already carries (`AnalyzeOpts::stamp_trial_record`).
    #[test]
    fn a_prefix_trials_written_schedule_keeps_the_uncapped_slices_mark() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.tmp_dir = Some(dir.path().to_path_buf());
        let target = PreemptionRecord::from_sched_events(critical(&[3, 5, 7], 1).failing_schedule)
            .with_uncapped_slices(Some(9_400_000));
        for (adopted, written) in [
            (None, 9_400_000),
            (Some(1_000), 9_400_000),
            (Some(12_000_000), 12_000_000),
        ] {
            options.trial_schedules_uncapped.set(adopted);
            let mut run = options
                .prefix_trial("prefix_round_001", &target, 2, None)
                .unwrap();
            let path = run.sched_path_in().to_path_buf();
            assert_eq!(
                detcore::preemptions::read_recorded_uncapped_slices(&path),
                Ok(Some(written)),
                "adopted {adopted:?}"
            );
        }
    }

    /// A prefix trial of a recording that notes its background starts keeps
    /// the starts its prefix reaches, the recording's format, and the
    /// lone-slice ends taken without a stop that only that format holds
    /// (`PreemptionRecord::replayed_prefix`). One of them here is followed at
    /// once by its thread's own check-in, so no other event marks it. Written
    /// in the trials' shared format below the starts' format, as every
    /// shorter prefix trial was, the record is refused ("record format
    /// Some(3) with 1 timeslice ends taken without a stop"), and the search
    /// fails at its first trial after the endpoint replays, as a partner
    /// team's `--prefix-search` run did on a `draw=run` seed. The last
    /// event keeps its mark too: a lone end decides nothing about who runs
    /// next, and without the mark the continuation's timeslice would decide
    /// its count, so the trial would depart at an event the prefix claims.
    #[test]
    fn a_prefix_trial_keeps_a_stopless_end_before_its_threads_check_in() {
        use detcore::preemptions::BackgroundStart;
        use detcore::preemptions::STOPLESS_SLICE_ENDS_FORMAT;
        let dir = tempfile::tempdir().unwrap();
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.tmp_dir = Some(dir.path().to_path_buf());
        let (lone, other) = (DetTid::from_raw(3), DetTid::from_raw(5));
        let check_in = SchedEvent {
            dettid: lone,
            op: detcore_model::schedule::Op::OtherInstructions,
            count: 1,
            start_rip: None,
            end_rip: None,
            end_time: None,
            stopless: false,
            instruction_offset: None,
        };
        let events = vec![
            SchedEvent::branches(lone, 10).taken_without_stop(),
            check_in,
            SchedEvent::branches(lone, 7),
            SchedEvent::branches(other, 4),
            SchedEvent::branches(lone, 9).taken_without_stop(),
            SchedEvent::branches(other, 2),
        ];
        let start = |after: u64| BackgroundStart {
            after,
            thread: other,
            call: after,
        };
        let mut value = serde_json::to_value(
            PreemptionRecord::from_sched_events(events)
                .with_format(Some(STOPLESS_SLICE_ENDS_FORMAT)),
        )
        .unwrap();
        value["background_starts"] = serde_json::to_value(vec![start(1), start(5)]).unwrap();
        let target: PreemptionRecord = serde_json::from_value(value).unwrap();
        target.validate().unwrap();
        assert!(target.notes_background_starts());

        let mut run = options
            .prefix_trial("prefix_round_001", &target, 5, None)
            .unwrap_or_else(|error| panic!("the prefix trial was refused: {error:#}"));
        let written = PreemptionReader::try_new(run.sched_path_in())
            .unwrap()
            .into_inner();
        written.validate().unwrap();
        assert_eq!(written.format_version(), Some(STOPLESS_SLICE_ENDS_FORMAT));
        assert!(written.notes_background_starts());
        assert_eq!(written.background_starts(), &[start(1)][..]);
        let marks: Vec<bool> = written
            .schedevents()
            .iter()
            .map(|event| event.stopless)
            .collect();
        assert_eq!(marks, [true, false, false, false, true]);
    }

    #[test]
    fn a_prefix_boundary_must_repeat_both_completed_outcomes() {
        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        let schedule =
            PreemptionRecord::from_sched_events(critical(&[3, 5, 7], 1).failing_schedule);
        // Trials 1..=4 search the boundary; trials 5 and 6 recheck its two sides.
        for changed_trial in [None, Some(5), Some(6)] {
            let mut trials = 0;
            let result = options.phase5_prefix_search_with(&schedule, |trial, len, _| {
                trials = trial;
                let target_met = len > 1;
                Ok(if Some(trial) == changed_trial {
                    !target_met
                } else {
                    target_met
                })
            });
            if let Some(changed) = changed_trial {
                let error = result
                    .err()
                    .expect("a contradicted boundary is not a decision");
                assert!(
                    error
                        .to_string()
                        .contains("no deciding event was established"),
                    "{error:#}"
                );
                assert_eq!(trials, changed);
            } else {
                assert_eq!(result.unwrap().decision, 1);
                assert_eq!(trials, 6);
            }
        }
    }

    #[test]
    fn a_completed_empty_prefix_record_is_distinct_from_a_missing_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.tmp_dir = Some(dir.path().to_path_buf());
        let schedule = PreemptionRecord::from_sched_events(Vec::new());
        let error = options
            .prefix_continuation("final_baseline_schedule", &schedule, 0, None, None, |_| {
                Ok(false)
            })
            .err()
            .expect("a missing record must not stand in for an observed empty trace");
        assert!(
            error.to_string().contains("no readable recorded schedule"),
            "{error:#}"
        );
        let (completed, _, _) = options
            .prefix_continuation("final_baseline_schedule", &schedule, 0, None, None, |run| {
                schedule
                    .write_to_disk(run.sched_path_out())
                    .map_err(anyhow::Error::msg)?;
                Ok(false)
            })
            .unwrap();
        assert!(!completed.target_met);
        assert!(completed.schedule.is_empty());
    }

    #[test]
    fn a_prefix_report_requires_completed_opposite_outcomes_even_without_stacks() {
        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        let events = critical(&[3, 5, 7], 1).failing_schedule;
        // The continuation runs another thread at the decision than the
        // target schedule, so the report is the two-thread one: one that runs
        // the same thread there is reported as a timing decision, which
        // replays both continuations.
        let continued = critical(&[3, 7, 5], 1).failing_schedule;
        // None denotes a timeout. All completed stack trials deliberately have
        // no stack artifact: diagnostic availability cannot prove an outcome.
        for (target, continuation, len, baseline, expected_error, expected_stacks) in [
            (Some(true), Some(false), 0, Some(false), None, 1),
            (Some(true), Some(false), 1, Some(false), None, 1),
            (Some(true), Some(false), 3, Some(false), None, 2),
            (
                Some(false),
                Some(false),
                3,
                Some(false),
                Some("final target"),
                1,
            ),
            (
                Some(true),
                Some(true),
                0,
                Some(false),
                Some("baseline prefix continuation"),
                1,
            ),
            (
                Some(true),
                Some(true),
                3,
                Some(false),
                Some("baseline prefix continuation"),
                1,
            ),
            (
                Some(true),
                Some(false),
                3,
                Some(true),
                Some("baseline stack replay"),
                2,
            ),
            (None, Some(false), 3, Some(false), Some("timeout"), 1),
            (Some(true), None, 3, Some(false), Some("timeout"), 1),
            (Some(true), Some(false), 3, None, Some("timeout"), 2),
        ] {
            let mut stacks = 0;
            let mut continuations = 0;
            let result = options.phase6_record_prefix_outputs_with(
                PrefixDecision {
                    schedule: PreemptionRecord::from_sched_events(events.clone()),
                    decision: 1,
                    continuation: None,
                },
                |runname, _, prefix, position, _| {
                    stacks += 1;
                    assert_eq!((prefix, position), (2, 1));
                    let target_met = if runname == "final_target_for_stacktraces" {
                        target
                    } else {
                        baseline
                    };
                    target_met
                        .map(|met| (met, None, None))
                        .ok_or_else(|| Error::new(RunTimeoutMarker))
                },
                |_, prefix, _| {
                    continuations += 1;
                    assert_eq!(prefix, 1);
                    Ok((
                        CompletedScheduleTrial {
                            target_met: continuation.ok_or_else(|| Error::new(RunTimeoutMarker))?,
                            schedule: continued[..len].to_vec(),
                        },
                        PathBuf::from("final_baseline_schedule.preempts"),
                        None,
                    ))
                },
            );
            if let Some(expected) = expected_error {
                let error = result.expect_err("unproven outcomes must not produce a causal report");
                if expected == "timeout" {
                    assert_stopped_trial(&error, "timeout");
                } else {
                    assert!(error.to_string().contains(expected), "{error:#}");
                }
            } else {
                let report = result.unwrap();
                assert!(report.header.contains("decides the outcome"));
                for event in [&report.critical_event1, &report.critical_event2] {
                    assert!(event.as_ref().is_some_and(|event| event.stack.is_none()));
                }
            }
            assert_eq!(stacks, expected_stacks);
            assert_eq!(continuations, usize::from(target == Some(true)));
        }
    }

    /// A valid record whose callback checkpoints end thread 3's slices at
    /// progress 10 and 15 and thread 5's at progress 4, with matching history
    /// rows, over `global`, and a recorded 4321 ns maximum timeslice.
    fn checkpointed_record(global: &[SchedEvent]) -> PreemptionRecord {
        let checkpoint = |row: usize, progress: u64, time: u64| {
            serde_json::json!({
                "history_index": row,
                "origin": {
                    "callback": "PmuTimer", "site": "Prehook", "progress": progress,
                    "last_op": "Branch", "time": time, "rcbs": progress
                }
            })
        };
        let record: PreemptionRecord = serde_json::from_value(serde_json::json!({
            "per_thread": {
                "3": {
                    "final_prio": 1000,
                    "prio_changes": [[100, 1000], [300, 1000]],
                    "preemption_rcbs": [10, 15]
                },
                "5": {"final_prio": 1000, "prio_changes": [[200, 1000]], "preemption_rcbs": [4]}
            },
            "global": global,
            "chaos_timeslice": 4321,
            "callback_checkpoints": {
                "3": [checkpoint(0, 10, 100), checkpoint(1, 15, 300)],
                "5": [checkpoint(0, 4, 200)]
            }
        }))
        .unwrap();
        record.validate().unwrap();
        record
    }

    /// Thread and branch count per event.
    fn branch_events(events: &[(i32, u32)]) -> Vec<SchedEvent> {
        events
            .iter()
            .map(|&(tid, count)| SchedEvent::branches(detcore::types::DetTid::from_raw(tid), count))
            .collect()
    }

    /// The threads a record's callback checkpoints name, and how many each.
    fn checkpoint_counts(record: &PreemptionRecord) -> Vec<(String, usize)> {
        let value = serde_json::to_value(record).unwrap();
        let mut counts: Vec<(String, usize)> = value["callback_checkpoints"]
            .as_object()
            .map(|points| {
                points
                    .iter()
                    .map(|(tid, rows)| (tid.clone(), rows.as_array().unwrap().len()))
                    .collect()
            })
            .unwrap_or_default();
        counts.sort();
        counts
    }

    /// Asserts that `result` is the refusal of a continuation (recorded at
    /// `path`) its prefix's checkpoints do not attach to, naming its first
    /// event that differs from the prefix.
    fn assert_unattached_checkpoints<T: std::fmt::Debug>(
        result: anyhow::Result<T>,
        path: &str,
        drift: &str,
    ) {
        let error = result.expect_err("a drifted continuation must not be replayed bare");
        assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
        let message = format!("{error:#}");
        for expected in [
            "HERMIT_CONTINUATION_CHECKPOINTS_UNATTACHED",
            path,
            drift,
            "no opposite-outcome pair was established",
            "kept in the workspace",
        ] {
            assert!(message.contains(expected), "no {expected:?}: {message}");
        }
    }

    /// Compare all prefix metadata, including each checkpoint's full origin
    /// and every priority-history row, independently of the continued events.
    fn assert_prefix_metadata(record: &PreemptionRecord, source: &PreemptionRecord, len: usize) {
        let prefix = source.schedule_prefix(len);
        prefix.validate().unwrap();
        let mut expected = serde_json::to_value(prefix).unwrap();
        let mut actual = serde_json::to_value(record).unwrap();
        expected.as_object_mut().unwrap().remove("global");
        actual.as_object_mut().unwrap().remove("global");
        assert_eq!(
            actual, expected,
            "a continued replay must retain all prefix metadata"
        );
    }

    /// Model a completed producer at the existing launch seam, then use the
    /// production file reader and completed-record admission before reporting.
    /// This exercises file/admission plumbing; it is not a native guest run.
    fn recorded_continuation_for_test(
        options: &AnalyzeOpts,
        runname: &str,
        source: &PreemptionRecord,
        len: usize,
        met: bool,
        events: &[SchedEvent],
    ) -> (CompletedScheduleTrial, PathBuf) {
        let (completed, path, _) = options
            .prefix_continuation(runname, source, len, None, None, |run| {
                let input = PreemptionReader::try_new(run.sched_path_in())?.into_inner();
                input.validate().map_err(anyhow::Error::msg)?;
                let input = serde_json::to_value(&input).unwrap();
                let prefix = serde_json::to_value(source.schedule_prefix(len)).unwrap();
                for field in ["callback_checkpoints", "per_thread"] {
                    assert_eq!(input[field], prefix[field], "prefix input lost {field}");
                }
                run.complete_for_test(met, events)?;
                assert!(run.has_launched());
                assert_eq!(run.is_a_match(), met);
                Ok(run.is_a_match())
            })
            .unwrap();
        let recorded = PreemptionReader::try_new(&path).unwrap().into_inner();
        recorded.validate().unwrap();
        RunData::require_complete_record(&recorded, &path).unwrap();
        assert_eq!(recorded.schedevents(), events);
        assert_eq!(completed.schedule, events);
        assert_eq!(completed.target_met, met);
        (completed, path)
    }

    /// A completed continuation can replay its prefix with other counts (a
    /// soft count mismatch) and still repeat the search's outcome. The
    /// prefix's callback checkpoints then attach to none of its events, so
    /// the two-thread report refuses it, naming the recorded continuation,
    /// before the stack-trace replay of the baseline. Before, it replayed the
    /// bare events instead, without the checkpoints or the rest of the
    /// record. A continuation that replayed the prefix exactly keeps the
    /// prefix's checkpoints, histories and metadata.
    #[test]
    fn a_prefix_report_refuses_a_continuation_its_checkpoints_do_not_attach_to() {
        // Thread 3's progress-10 checkpoint is the one the first two events keep.
        let schedule =
            checkpointed_record(&branch_events(&[(3, 10), (5, 4), (7, 1), (7, 1), (3, 5)]));
        // Without event #2 thread 3 runs there instead: the two-thread report.
        let exact = branch_events(&[(3, 10), (5, 4), (3, 5), (7, 1), (7, 1)]);
        let drifted = branch_events(&[(3, 11), (5, 4), (3, 4), (7, 1), (7, 1)]);
        for continued in [&exact, &drifted] {
            let dir = tempfile::tempdir().unwrap();
            let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
            options.tmp_dir = Some(dir.path().to_path_buf());
            let mut replays = Vec::new();
            let mut artifact = None;
            let result = options.phase6_record_prefix_outputs_with(
                PrefixDecision {
                    schedule: schedule.clone(),
                    decision: 2,
                    continuation: None,
                },
                |runname, record, len, position, _trace_from| {
                    assert_eq!((len, position), (3, 2));
                    replays.push((runname.to_owned(), record.clone()));
                    Ok((runname == "final_target_for_stacktraces", None, None))
                },
                |record, len, _trace| {
                    assert_eq!(len, 2);
                    let (completed, path) = recorded_continuation_for_test(
                        &options,
                        "final_baseline_schedule",
                        record,
                        len,
                        false,
                        continued,
                    );
                    artifact = Some((path.clone(), std::fs::read(&path)?));
                    Ok((completed, path, None))
                },
            );
            let (path, bytes) = artifact.expect("the baseline continuation was recorded");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                bytes,
                "retain completed diagnostics"
            );
            if continued == &drifted {
                assert_unattached_checkpoints(
                    result,
                    path.to_str().unwrap(),
                    "its event #0 is (tid3 cnt=11 Branch), where the prefix has (tid3 cnt=10 \
                     Branch)",
                );
                let names: Vec<&str> = replays.iter().map(|(name, _)| name.as_str()).collect();
                assert_eq!(names, ["final_target_for_stacktraces"]);
            } else {
                assert!(result.unwrap().header.contains("decides the outcome"));
                let (name, baseline) = &replays[1];
                assert_eq!(name, "final_baseline_for_stacktraces");
                assert_eq!(baseline.schedevents(), &exact);
                assert_eq!(checkpoint_counts(baseline), [("3".to_owned(), 1)]);
                assert_eq!(baseline.chaos_timeslice(), Some(4321));
                assert_prefix_metadata(baseline, &schedule, 2);
                baseline.validate().unwrap();
            }
        }
    }

    /// The timing report replays both continuations under their prefixes'
    /// checkpoints, so it refuses either one they do not attach to, before
    /// any stack-trace replay, although both outcomes repeat the search's:
    /// the continuation with the deciding event (thread 5's count drifted)
    /// and the one without it (thread 3's). Exact continuations keep the
    /// checkpoints each prefix reaches, and the record's metadata.
    #[test]
    fn a_timing_report_refuses_continuations_their_checkpoints_do_not_attach_to() {
        let schedule =
            checkpointed_record(&branch_events(&[(3, 10), (5, 4), (7, 1), (7, 1), (3, 5)]));
        // Thread 7 runs at event #2 with and without it: two events with it,
        // one without.
        let with = branch_events(&[(3, 10), (5, 4), (7, 1), (7, 1), (3, 5)]);
        let without = branch_events(&[(3, 10), (5, 4), (7, 1), (3, 5), (7, 1)]);
        let with_drifted = branch_events(&[(3, 10), (5, 5), (7, 1), (7, 1), (3, 5)]);
        let without_drifted = branch_events(&[(3, 11), (5, 4), (7, 1), (3, 4), (7, 1)]);
        for (target_continued, continued, refused) in [
            (&with, &without, None),
            (
                &with_drifted,
                &without,
                Some((
                    true,
                    "its event #1 is (tid5 cnt=5 Branch), where the prefix has (tid5 cnt=4 Branch)",
                )),
            ),
            (
                &with,
                &without_drifted,
                Some((
                    false,
                    "its event #0 is (tid3 cnt=11 Branch), where the prefix has (tid3 cnt=10 \
                     Branch)",
                )),
            ),
            (
                &with_drifted,
                &without_drifted,
                Some((
                    true,
                    "its event #1 is (tid5 cnt=5 Branch), where the prefix has (tid5 cnt=4 Branch)",
                )),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
            options.tmp_dir = Some(dir.path().to_path_buf());
            let (baseline, baseline_path) = recorded_continuation_for_test(
                &options,
                "final_baseline_schedule",
                &schedule,
                2,
                false,
                continued,
            );
            let baseline_bytes = std::fs::read(&baseline_path).unwrap();
            let mut target_artifact = None;
            let replays = std::cell::RefCell::new(Vec::new());
            let result = options.report_timing_decision_with(
                &schedule,
                2,
                None,
                (true, &None),
                (&baseline.schedule, &baseline_path, &mut None),
                (
                    |record, len| {
                        assert_eq!(len, 3);
                        let (completed, path) = recorded_continuation_for_test(
                            &options,
                            "final_target_schedule",
                            record,
                            len,
                            true,
                            target_continued,
                        );
                        target_artifact = Some((path.clone(), std::fs::read(&path)?));
                        Ok((completed, path, None))
                    },
                    |runname, record, _, _| {
                        replays
                            .borrow_mut()
                            .push((runname.to_owned(), record.clone()));
                        Ok((runname == "final_target_next_for_stacktraces", None))
                    },
                ),
            );
            let (target_path, target_bytes) =
                target_artifact.expect("the target continuation was recorded");
            for (path, bytes) in [
                (&target_path, &target_bytes),
                (&baseline_path, &baseline_bytes),
            ] {
                assert_eq!(
                    &std::fs::read(path).unwrap(),
                    bytes,
                    "retain completed diagnostics"
                );
            }
            match refused {
                Some((target, drift)) => {
                    let path = if target { &target_path } else { &baseline_path };
                    assert_unattached_checkpoints(result, path.to_str().unwrap(), drift);
                    assert!(replays.borrow().is_empty(), "no stack-trace replay may run");
                }
                None => {
                    assert!(result.unwrap().is_some());
                    let replays = replays.into_inner();
                    let names: Vec<&str> = replays.iter().map(|(name, _)| name.as_str()).collect();
                    assert_eq!(
                        names,
                        [
                            "final_target_next_for_stacktraces",
                            "final_baseline_next_for_stacktraces"
                        ]
                    );
                    let [(_, with_record), (_, without_record)] = &replays[..] else {
                        unreachable!()
                    };
                    assert_eq!(with_record.schedevents(), &with);
                    assert_eq!(without_record.schedevents(), &without);
                    // The first three events reach both checkpoints thread 3
                    // and thread 5 end there; the first two only thread 3's,
                    // as thread 5's slice still runs at their end.
                    assert_eq!(
                        checkpoint_counts(with_record),
                        [("3".to_owned(), 1), ("5".to_owned(), 1)]
                    );
                    assert_eq!(checkpoint_counts(without_record), [("3".to_owned(), 1)]);
                    assert_prefix_metadata(with_record, &schedule, 3);
                    assert_prefix_metadata(without_record, &schedule, 2);
                    for record in [with_record, without_record] {
                        assert_eq!(record.chaos_timeslice(), Some(4321));
                        record.validate().unwrap();
                    }
                }
            }
        }
    }

    fn critical(tids: &[i32], index: usize) -> CriticalSchedule {
        let schedule: Vec<SchedEvent> = tids
            .iter()
            .map(|&tid| SchedEvent::branches(detcore::types::DetTid::from_raw(tid), 1))
            .collect();
        CriticalSchedule {
            failing_schedule: schedule.clone(),
            passing_schedule: schedule,
            critical_event_index: index,
        }
    }

    /// A `--prefix-search` trial replays the target record's first events
    /// together with the callback checkpoints of the slices those events
    /// end, so its slices end where the recording's did; a checkpoint past
    /// the prefix is dropped, and so is the one at its end while an event
    /// follows: that slice end is the next event's decision.
    /// A check of the baseline keeps the checkpoints of the baseline's own
    /// prefix, one event shorter than the target's, and neither keeps any
    /// past where the edit starts.
    #[test]
    fn a_check_keeps_the_checkpoints_of_its_own_runs_prefix() {
        assert_eq!(check_prefix_len(10, "target", 20), 10);
        assert_eq!(check_prefix_len(10, "baseline", 20), 9);
        assert_eq!(check_prefix_len(10, "target", 4), 4);
        assert_eq!(check_prefix_len(10, "baseline", 4), 4);
    }

    #[test]
    fn a_prefix_trial_keeps_the_target_checkpoints_within_its_prefix() {
        let parent = tempfile::tempdir().unwrap();
        let tmp_dir = format!("--tmp-dir={}", parent.path().display());
        let mut options =
            AnalyzeOpts::try_parse_from(["analyze", tmp_dir.as_str(), "--", "/bin/true"]).unwrap();
        let _workspace = options.phase0_initialize(Retention::Remove).unwrap();
        let branches = |tid: i32, count: u32| {
            serde_json::json!({
                "dettid": tid, "op": "Branch", "count": count,
                "start_rip": null, "end_rip": null, "end_time": null
            })
        };
        let checkpoint = |row: usize, progress: u64, time: u64| {
            serde_json::json!({
                "history_index": row,
                "origin": {
                    "callback": "PmuTimer", "site": "Prehook", "progress": progress,
                    "last_op": "Branch", "time": time, "rcbs": progress
                }
            })
        };
        let target: PreemptionRecord = serde_json::from_value(serde_json::json!({
            "per_thread": {
                "3": {
                    "final_prio": 1000,
                    "prio_changes": [[100, 1000], [300, 1000]],
                    "preemption_rcbs": [10, 15]
                },
                "5": {"final_prio": 1000, "prio_changes": [[200, 1000]], "preemption_rcbs": [4]}
            },
            "global": [branches(3, 10), branches(5, 4), branches(3, 5)],
            "callback_checkpoints": {
                "3": [checkpoint(0, 10, 100), checkpoint(1, 15, 300)],
                "5": [checkpoint(0, 4, 200)]
            }
        }))
        .unwrap();
        target.validate().unwrap();
        for (len, kept) in [(0, 0), (1, 0), (2, 1), (3, 3)] {
            let mut run = options
                .prefix_trial("prefix_round", &target, len, None)
                .unwrap();
            let written: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(run.sched_path_in()).unwrap())
                    .unwrap();
            assert_eq!(written["global"].as_array().unwrap().len(), len);
            let points: usize = ["3", "5"]
                .iter()
                .map(|tid| {
                    written["callback_checkpoints"][tid]
                        .as_array()
                        .map_or(0, |points| points.len())
                })
                .sum();
            assert_eq!(points, kept, "prefix of {len}: {written}");
            PreemptionReader::new(run.sched_path_in())
                .load_all()
                .validate()
                .unwrap();
        }
    }

    /// A prefix stack trial asks for its stack by schedule position
    /// (`--stacktrace-at-schedule-positions`), not by traced index: a trial
    /// that makes a polling retry its recording did not make would otherwise
    /// print a neighbouring event's stack
    /// (https://github.com/rrnewton/hermit/issues/4917). The request names the
    /// position, its stack file, and the replayed prefix, and the trial's
    /// repro command carries the option.
    #[test]
    fn a_prefix_stack_trial_requests_its_stack_by_schedule_position() {
        let parent = tempfile::tempdir().unwrap();
        let tmp_dir = format!("--tmp-dir={}", parent.path().display());
        let mut options =
            AnalyzeOpts::try_parse_from(["analyze", tmp_dir.as_str(), "--", "/bin/true"]).unwrap();
        let _workspace = options.phase0_initialize(Retention::Remove).unwrap();
        let tid = detcore::types::DetTid::from_raw(3);
        let target = PreemptionRecord::from_sched_events(vec![
            SchedEvent::branches(tid, 10),
            SchedEvent::branches(tid, 4),
            SchedEvent::branches(tid, 5),
        ]);
        let (run, stack_path) = options
            .prefix_stack_trial("final_target_for_stacktraces", &target, 3, 2, None)
            .unwrap();
        let config = &run.runopts.det_opts.det_config;
        assert!(config.stacktrace_at_schedule_positions);
        assert_eq!(config.stacktrace_event, vec![(2, Some(stack_path))]);
        assert!(config.replay_schedule_from.is_some());
        assert!(
            run.to_repro()
                .contains(" --stacktrace-at-schedule-positions"),
            "{}",
            run.to_repro()
        );
    }

    /// A candidate's check keeps the callback checkpoints of the unchanged
    /// events it replays, and refuses an edit they do not fit instead of
    /// replaying a bare schedule.
    #[test]
    fn a_candidate_check_refuses_checkpoints_that_do_not_fit_its_edit() {
        let branches = |tid: i32, count: u32| {
            serde_json::json!({
                "dettid": tid, "op": "Branch", "count": count,
                "start_rip": null, "end_rip": null, "end_time": null
            })
        };
        let checkpoint = |row: usize, progress: u64, time: u64| {
            serde_json::json!({
                "history_index": row,
                "origin": {
                    "callback": "PmuTimer", "site": "Prehook", "progress": progress,
                    "last_op": "Branch", "time": time, "rcbs": progress
                }
            })
        };
        let recorded: PreemptionRecord = serde_json::from_value(serde_json::json!({
            "per_thread": {
                "3": {
                    "final_prio": 1000,
                    "prio_changes": [[100, 1000], [300, 1000]],
                    "preemption_rcbs": [10, 15]
                },
                "5": {"final_prio": 1000, "prio_changes": [[200, 1000]], "preemption_rcbs": [4]}
            },
            "global": [branches(3, 10), branches(5, 4), branches(3, 5)],
            "callback_checkpoints": {
                "3": [checkpoint(0, 10, 100), checkpoint(1, 15, 300)],
                "5": [checkpoint(0, 4, 200)]
            }
        }))
        .unwrap();
        recorded.validate().unwrap();
        let event = |value| serde_json::from_value::<SchedEvent>(value).unwrap();
        // The first two events unchanged, then the edit: their checkpoints
        // carry over.
        let fits = [branches(3, 10), branches(5, 4), branches(5, 2)].map(event);
        let kept = candidate_check_record(&recorded, 2, &fits).unwrap();
        assert_eq!(kept.schedevents(), &fits[..]);
        assert_eq!(
            serde_json::to_value(&kept).unwrap()["callback_checkpoints"]["3"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        // An edit that leaves out an unchanged event the checkpoints name.
        let error = candidate_check_record(&recorded, 2, &[event(branches(5, 4))]).unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::app::container::PolicyRefusal>()
                .is_some(),
            "{error:#}"
        );
        let error = error.to_string();
        assert!(
            error.starts_with(
                "HERMIT_CANDIDATE_CHECK_CHECKPOINTS: the callback checkpoints of the recording's \
                 first 2 events do not fit"
            ),
            "{error}"
        );
    }

    /// The final prefix report repeats the trial's counter caveat in its
    /// JSON and immediately below its banner, and omits it for exact counters.
    #[test]
    fn a_prefix_report_keeps_the_branch_counter_caveat_in_json_and_under_its_banner() {
        let mut options =
            AnalyzeOpts::try_parse_from(["analyze", "--prefix-search", "--", "/bin/true"]).unwrap();
        let schedule = vec![SchedEvent::branches(
            detcore::types::DetTid::from_raw(3),
            10,
        )];
        for inexact in [false, true] {
            options.inexact_branch_counter = if inexact {
                || Some("SpecLockMap is enabled".to_owned())
            } else {
                || None
            };
            let mut warnings = Vec::new();
            options
                .admit_branch_counter(&mut |line| warnings.push(line.to_owned()))
                .unwrap();
            assert_eq!(warnings.len(), usize::from(inexact));
            let expected = warnings.first().map(|line| line.trim_end());
            let report = options.prefix_report(&schedule, 0, &schedule, ([None, None], None), None);
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(
                json.get("branch_counter_warning")
                    .and_then(|value| value.as_str()),
                expected
            );
            let banner = prefix_report_banner(&report);
            let mut lines = banner.lines();
            assert_eq!(lines.next(), Some(""));
            assert_eq!(
                lines.next(),
                Some(
                    "------------------------------ hermit analyze report ------------------------------"
                )
            );
            assert_eq!(lines.next(), expected);
            assert_eq!(lines.next(), None);
        }
    }

    /// The sentences a `--prefix-search` report gives its stacks present two
    /// threads at the deciding event as the pair whose order decides the
    /// outcome, and one thread, which the scheduler runs there without the
    /// event too, as that one thread: never as a race with itself.
    #[test]
    fn a_prefix_report_says_when_both_stacks_are_one_thread() {
        let (reader, binder) = (
            detcore::types::DetTid::from_raw(7),
            detcore::types::DetTid::from_raw(9),
        );
        let pair = stack_pair_sentences(binder, Some(reader));
        assert!(
            pair.contains("stack2 is the thread that runs there instead"),
            "{pair}"
        );
        assert!(pair.contains("which of the two runs first"), "{pair}");

        let one = stack_pair_sentences(reader, Some(reader));
        assert!(one.contains("both belong to thread 7"), "{one}");
        assert!(one.contains("not two threads racing"), "{one}");
        for race in ["runs there instead", "which of the two runs first"] {
            assert!(!one.contains(race), "{race:?} in\n{one}");
        }

        // A run without the event that ended before it keeps the usual
        // sentences: its stack2 is empty, and a warning says why.
        assert_eq!(stack_pair_sentences(reader, None), pair);
    }

    /// The timing report names the continuations' recorded schedules in the
    /// workspace. The report outlives a workspace analyze removes, so the
    /// sentence then says the files are gone and how to keep them; with
    /// --keep-tmp or --verbose it does not.
    #[test]
    fn the_report_says_when_the_files_it_names_are_removed() {
        let removed =
            continuation_files_sentence(3, "with.events", "without.events", Retention::Remove);
        assert!(
            removed.starts_with(
                "Event numbers after #3 are positions in each continuation's recorded schedule, \
                 in the workspace: with.events with the event, without.events without it."
            ) && removed.contains("Analyze removes its workspace when it finishes")
                && removed.contains("--keep-tmp"),
            "{removed}"
        );
        for kept in ["--keep-tmp", "--verbose"] {
            let sentence = continuation_files_sentence(
                3,
                "with.events",
                "without.events",
                Retention::Keep {
                    because: Some(kept),
                },
            );
            assert!(!sentence.contains("removes"), "{sentence}");
        }
    }

    /// A bisection trial replays its schedule with the callback checkpoints,
    /// per-thread histories and epoch of the endpoint record it shares the
    /// longest prefix with (on a tie, one it replays whole, then the first),
    /// as far as that prefix reaches: an endpoint replayed whole keeps all of
    /// its checkpoints, and one that shares nothing is written as events
    /// alone. A schedule edited right after its first event keeps none of the
    /// target's checkpoints, though it takes the target's histories and
    /// epoch: the one at that event's progress ended its slice, which decides
    /// the edited event, so the scheduler decides it, as in a prefix trial
    /// (`PreemptionRecord::schedule_prefix`).
    #[test]
    fn a_bisection_trial_keeps_the_checkpoints_of_the_part_it_shares_with_an_endpoint() {
        let parent = tempfile::tempdir().unwrap();
        let tmp_dir = format!("--tmp-dir={}", parent.path().display());
        let mut options =
            AnalyzeOpts::try_parse_from(["analyze", tmp_dir.as_str(), "--", "/bin/true"]).unwrap();
        let retention = options.workspace_retention();
        let _workspace = options.phase0_initialize(retention).unwrap();
        let branches = |tid: u64, count: u32| {
            serde_json::json!({
                "dettid": tid, "op": "Branch", "count": count,
                "start_rip": null, "end_rip": null, "end_time": null
            })
        };
        let checkpoint = |row: usize, progress: u64, time: u64| {
            serde_json::json!({
                "history_index": row,
                "origin": {
                    "callback": "PmuTimer", "site": "Prehook", "progress": progress,
                    "last_op": "Branch", "time": time, "rcbs": progress
                }
            })
        };
        let target: PreemptionRecord = serde_json::from_value(serde_json::json!({
            "per_thread": {"3": {
                "final_prio": 1000,
                "prio_changes": [[100, 1000], [200, 1000]],
                "preemption_rcbs": [10, 15]
            }},
            "global": [branches(3, 10), branches(3, 5)],
            "epoch": "2026-01-01T00:00:00Z",
            "callback_checkpoints": {"3": [checkpoint(0, 10, 100), checkpoint(1, 15, 200)]}
        }))
        .unwrap();
        target.validate().unwrap();
        let events = |list: Vec<serde_json::Value>| -> Vec<SchedEvent> {
            serde_json::from_value(serde_json::Value::Array(list)).unwrap()
        };
        // The baseline has the same events and no checkpoints: on the tie the
        // target, listed first, is the source.
        let baseline = PreemptionRecord::from_sched_events(target.schedevents().clone());
        let path = parent.path().join("trial.preempts");
        // A second endpoint whose schedule only starts with the target's
        // first event, and keeps no checkpoints.
        let short = PreemptionRecord::from_sched_events(events(vec![branches(3, 10)]));
        // (sources, schedule, checkpoints kept, whether the target's histories
        // and epoch come with them)
        for (sources, schedule, kept, from_target) in [
            (
                [&target, &baseline],
                events(vec![branches(3, 10), branches(3, 5)]),
                2,
                true,
            ),
            (
                [&target, &baseline],
                events(vec![branches(3, 10), branches(5, 5), branches(3, 5)]),
                0,
                true,
            ),
            (
                [&target, &baseline],
                events(vec![branches(5, 5), branches(3, 10)]),
                0,
                false,
            ),
            // The longer shared prefix wins, whichever source is listed first.
            (
                [&short, &target],
                events(vec![branches(3, 10), branches(3, 5)]),
                2,
                true,
            ),
            // A source that ends where the schedule goes on keeps its last
            // slice end: no event of its own follows it.
            (
                [&target, &short],
                events(vec![branches(3, 10), branches(3, 5), branches(5, 1)]),
                2,
                true,
            ),
            // On a tie, the source replayed whole wins.
            ([&target, &short], events(vec![branches(3, 10)]), 0, false),
        ] {
            options
                .write_trial_schedule_from(schedule.clone(), &sources, &path)
                .unwrap();
            let written = PreemptionReader::new(&path).load_all();
            written.validate().unwrap();
            assert_eq!(written.schedevents(), &schedule);
            let points = serde_json::to_value(&written).unwrap()["callback_checkpoints"]["3"]
                .as_array()
                .map_or(0, |points| points.len());
            assert_eq!(points, kept, "{schedule:?}");
            assert_eq!(written.epoch().is_some(), from_target, "{schedule:?}");
            assert_eq!(
                serde_json::to_value(&written).unwrap()["per_thread"]
                    .as_object()
                    .map_or(0, |rows| rows.len()),
                usize::from(from_target),
                "{schedule:?}"
            );
        }
    }

    /// A workspace kept for the level `--guest-log` gave names the option, and
    /// HERMIT_LOG too when the level came from that variable.
    #[test]
    fn a_workspace_kept_for_the_guest_log_level_names_its_source() {
        let mut options =
            AnalyzeOpts::try_parse_from(["analyze", "-g", "debug", "--", "/bin/true"]).unwrap();
        assert_eq!(
            options.workspace_retention(),
            Retention::Keep {
                because: Some("--guest-log")
            }
        );
        options.guest_log_from_env = true;
        assert_eq!(
            options.workspace_retention(),
            Retention::Keep {
                because: Some("--guest-log (HERMIT_LOG)")
            }
        );
    }

    /// `--tmp-dir` names the directory the workspace is created in, and is
    /// created if it is missing. The workspace goes when analyze is done
    /// with it, unless `--keep-tmp`, `--verbose`, or `--trial-log` above warn
    /// keeps it (not `--selfcheck`, though it writes run logs there too);
    /// the `--tmp-dir` stays.
    #[test]
    fn the_workspace_is_created_in_the_tmp_dir() {
        for (option, kept) in [
            (None, None),
            (Some("--keep-tmp"), Some("--keep-tmp")),
            (Some("--verbose"), Some("--verbose")),
            (Some("--selfcheck"), None),
            (Some("--trial-log=debug"), Some("--trial-log")),
            (Some("--trial-log=warn"), None),
        ] {
            let parent = tempfile::tempdir().unwrap();
            let requested = parent.path().join("not-yet-created");
            let tmp_dir = format!("--tmp-dir={}", requested.display());
            let mut argv = vec!["analyze", tmp_dir.as_str(), "--", "/bin/true"];
            argv.splice(1..1, option);
            let mut options = AnalyzeOpts::try_parse_from(argv).unwrap();
            let retention = options.workspace_retention();
            assert_eq!(
                retention,
                match kept {
                    Some(because) => Retention::Keep {
                        because: Some(because),
                    },
                    None => Retention::Remove,
                },
                "{option:?}"
            );
            let guard = options.phase0_initialize(retention).unwrap();
            let workspace = options.get_tmp().unwrap().to_path_buf();
            assert_eq!(
                workspace.parent(),
                Some(std::fs::canonicalize(&requested).unwrap().as_path())
            );
            assert!(workspace.is_dir(), "{}", workspace.display());
            drop(guard);
            assert_eq!(
                workspace.exists(),
                kept.is_some(),
                "{option:?}: {}",
                workspace.display()
            );
            assert!(requested.is_dir(), "{}", requested.display());
        }

        // Through a symlink, the workspace is named by its canonical path.
        let parent = tempfile::tempdir().unwrap();
        let real = parent.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let tmp_dir = format!("--tmp-dir={}", link.display());
        let mut options =
            AnalyzeOpts::try_parse_from(["analyze", tmp_dir.as_str(), "--", "/bin/true"]).unwrap();
        let _guard = options.phase0_initialize(Retention::Remove).unwrap();
        let workspace = options.get_tmp().unwrap();
        assert_eq!(
            workspace.parent(),
            Some(std::fs::canonicalize(&real).unwrap().as_path()),
            "{}",
            workspace.display()
        );
    }

    /// The configuration the default search runs with lets two replays of
    /// one schedule differ by a few branches and still count as one trace
    /// only on a host whose branch counter is not exact.
    #[test]
    fn replays_tolerate_branch_skid_only_on_an_inexact_counter() {
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.inexact_branch_counter = || None;
        assert_eq!(
            options.bisect_config().max_branch_count_jitter,
            None,
            "an exact counter"
        );
        options.inexact_branch_counter = || Some("SpecLockMap is enabled".to_string());
        assert_eq!(
            options.bisect_config().max_branch_count_jitter,
            Some(INEXACT_COUNTER_BRANCH_JITTER)
        );
    }

    /// Prefix outcomes need not be monotone: here replaying none of the
    /// schedule meets the target (Met(0)), an interior prefix misses it
    /// (Missed(4)) and the whole schedule meets it again (Met(10)). The
    /// endpoint check tries only the empty prefix, so the verdict reports
    /// what that trial observed and nothing more: the target reproduced
    /// without the schedule and no event localized, never that no event
    /// decides the outcome or that it does not depend on a chaos decision.
    /// With the empty prefix missing instead, the same check finds the
    /// endpoints a search can use.
    #[test]
    fn a_target_met_without_the_schedule_is_reported_as_only_that() {
        let continuation = [Some(NonZeroU64::new(1000).unwrap())];
        let mut tried = Vec::new();
        let error = choose_continuation(&continuation, 10, |prefix, _| {
            tried.push(prefix);
            Ok(prefix != 4)
        })
        .unwrap_err();
        assert_eq!(tried, [0], "only the empty prefix is tried");
        let verdict = error
            .downcast_ref::<AnalyzeVerdict>()
            .unwrap_or_else(|| panic!("not a verdict: {error:#}"));
        assert_eq!(verdict.verdict(), Verdict::ReproducedWithoutSchedule);
        assert_eq!(
            verdict.class_line(),
            "HERMIT_ANALYZE_VERDICT class=reproduced-without-schedule"
        );
        let header = verdict.to_string();
        for expected in [
            "the target is reproduced without the target schedule: replaying none of the target \
             schedule and then scheduling without chaos, the scheduler alone already meets the \
             target criteria at a 1000 ns timeslice",
            "and it localizes no event here",
            "Only that empty prefix was tried; a longer prefix may still miss the target",
        ] {
            assert!(header.contains(expected), "no {expected:?} in {header}");
        }
        for overclaim in [
            "no event of the target schedule decides",
            "does not depend on a chaos decision",
        ] {
            assert!(!header.contains(overclaim), "{overclaim:?} in {header}");
        }
        tried.clear();
        let usable = choose_continuation(&continuation, 10, |prefix, _| {
            tried.push(prefix);
            Ok(prefix != 0 && prefix != 4)
        })
        .unwrap();
        assert_eq!((usable, tried), (continuation[0], vec![0, 10]));
    }

    /// The prefix search finds the event at which the outcome flips, wherever
    /// it lies, in about log2(len) trials once its endpoints differ.
    #[test]
    fn the_prefix_search_finds_the_deciding_event() {
        for (len, decision) in [
            (1, 0),
            (2, 1),
            (37_710, 0),
            (37_710, 33_225),
            (37_710, 37_709),
        ] {
            let mut trials = 0;
            let found = search_prefix_boundary(len, |prefix| {
                trials += 1;
                Ok(prefix > decision)
            })
            .unwrap();
            assert_eq!(found, decision, "len {len}");
            assert!(
                trials <= (len as f64).log2().ceil() as usize,
                "{trials} trials"
            );
        }
    }

    /// `auto` continues at the run's own timeslice, then at hermit's default
    /// 200 ms when that is coarser, never at a shorter one; a run without PMU
    /// timeslices continues as it is.
    #[test]
    fn auto_continuations_only_get_coarser() {
        let ns = |nanos: u64| NonZeroU64::new(nanos);
        assert_eq!(continuation_candidates(ns(200_000_000)), [ns(200_000_000)]);
        assert_eq!(
            continuation_candidates(ns(1_000)),
            [ns(1_000), ns(200_000_000)]
        );
        assert_eq!(continuation_candidates(ns(500_000_000)), [ns(500_000_000)]);
        assert_eq!(continuation_candidates(None), [None]);
    }

    #[test]
    fn an_empty_target_schedule_is_refused_before_endpoint_trials() {
        let mut trials = 0;
        let error = choose_continuation(&[NonZeroU64::new(1000)], 0, |_, _| {
            trials += 1;
            Ok(false)
        })
        .unwrap_err();
        assert_eq!(trials, 0, "an empty schedule has no distinct endpoints");
        assert!(
            error.to_string().contains("target schedule is empty"),
            "{error}"
        );
        assert!(!error.to_string().contains("replay"), "{error}");
    }

    #[test]
    fn a_drawn_prefix_applies_its_chosen_continuation_at_launch() {
        use clap::CommandFactory as _;

        let dir = tempfile::tempdir().unwrap();
        let mut options = AnalyzeOpts::try_parse_from([
            "analyze",
            "--prefix-search",
            "--",
            "--max-timeslice=4321",
            "/bin/true",
        ])
        .unwrap();
        options.tmp_dir = Some(dir.path().to_path_buf());
        let target = PreemptionRecord::from_sched_events(vec![SchedEvent::branches(
            detcore::types::DetTid::from_raw(3),
            1,
        )])
        .with_chaos_timeslice(Some(4321));
        for nanos in [4321, 200_000_000] {
            let chosen = NonZeroU64::new(nanos);
            let mut run = options
                .prefix_trial("drawn_prefix", &target, 1, chosen)
                .unwrap();
            let written = PreemptionReader::try_new(run.sched_path_in())
                .unwrap()
                .into_inner();
            assert_eq!(written.chaos_timeslice(), Some(nanos));
            assert_eq!(written.schedevents(), target.schedevents());
            for _ in 0..2 {
                run.runopts.validate_args_with_perf_support(true).unwrap();
                assert_eq!(run.runopts.det_opts.det_config.max_timeslice, chosen);
            }
            let command = shell_words::split(&format!("hermit run {}", run.runopts)).unwrap();
            let matches = crate::app::Args::command()
                .try_get_matches_from(&command)
                .unwrap();
            let args = crate::app::args_from_matches_with_clock(&matches, || {
                panic!("the reproducer must preserve its fixed epoch");
            })
            .unwrap();
            let crate::app::Subcommand::Run(mut replay) = args.command else {
                panic!("not a run command");
            };
            replay.validate_args_with_perf_support(true).unwrap();
            assert_eq!(replay.det_opts.det_config.max_timeslice, chosen);
        }
        assert_eq!(
            target.chaos_timeslice(),
            Some(4321),
            "keep the source record intact"
        );

        let original = dir.path().join("original.json");
        target.write_to_disk(&original).unwrap();
        let replay_arg = format!("--replay-schedule-from={}", original.display());
        let matches = crate::app::Args::command()
            .try_get_matches_from([
                "hermit",
                "run",
                "--max-timeslice=200000000",
                &replay_arg,
                "/bin/true",
            ])
            .unwrap();
        let args =
            crate::app::args_from_matches_with_clock(&matches, || std::time::UNIX_EPOCH).unwrap();
        let crate::app::Subcommand::Run(mut mismatched) = args.command else {
            panic!("not a run command");
        };
        let error = mismatched
            .validate_args_with_perf_support(true)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("pass --max-timeslice=4321"),
            "{error:#}"
        );
    }

    #[test]
    fn prefix_candidates_use_the_recorded_and_resolved_maximum() {
        for (recorded, range, expected) in [
            (Some(4321), None, 4321),
            (Some(500_000_000), None, 500_000_000),
            (None, Some("1000..5000000"), 5_000_000),
            (None, Some("1000..500000000"), 500_000_000),
        ] {
            let mut argv = vec!["analyze".to_string(), "--prefix-search".into(), "--".into()];
            if let Some(range) = range {
                argv.extend(["--chaos".into(), format!("--chaos-timeslice-range={range}")]);
            }
            argv.push("/bin/true".into());
            let options = AnalyzeOpts::try_parse_from(argv).unwrap();
            let target = PreemptionRecord::from_sched_events(vec![SchedEvent::branches(
                detcore::types::DetTid::from_raw(3),
                1,
            )])
            .with_chaos_timeslice(recorded);
            let mut tried = Vec::new();
            let found = options
                .phase5_prefix_search_with(&target, |_, len, timeslice| {
                    tried.push(timeslice);
                    Ok(len != 0)
                })
                .unwrap();
            assert_eq!(found.continuation, NonZeroU64::new(expected));
            assert!(
                tried
                    .iter()
                    .all(|timeslice| *timeslice == NonZeroU64::new(expected))
            );
        }
        for (recorded, continuation, admitted) in [
            (4321, 4321, true),
            (4321, 4320, false),
            (500_000_000, 200_000_000, false),
        ] {
            let options = AnalyzeOpts::try_parse_from([
                "analyze".to_owned(),
                "--prefix-search".into(),
                format!("--continuation-timeslice={continuation}"),
                "--".into(),
                "/bin/true".into(),
            ])
            .unwrap();
            let target = PreemptionRecord::from_sched_events(vec![SchedEvent::branches(
                detcore::types::DetTid::from_raw(3),
                1,
            )])
            .with_chaos_timeslice(Some(recorded));
            let mut trials = 0;
            let found = options.phase5_prefix_search_with(&target, |_, len, timeslice| {
                trials += 1;
                assert_eq!(timeslice, NonZeroU64::new(continuation));
                Ok(len != 0)
            });
            if admitted {
                assert_eq!(found.unwrap().continuation, NonZeroU64::new(continuation));
                assert!(trials > 0);
            } else {
                let error = found
                    .err()
                    .expect("an unsound continuation must be refused");
                assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
                assert_eq!(trials, 0, "refuse before starting a prefix trial");
            }
        }
    }

    #[test]
    fn continuation_admission_follows_recorded_timeslice_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("drawn.json");
        for (recorded, continuation, admitted) in [
            (4321, 4321, true),
            (4321, 4320, false),
            (500_000_000, 500_000_000, true),
            (500_000_000, 200_000_000, false),
        ] {
            PreemptionRecord::from_sched_events_with_identity(
                Vec::new(),
                Some(detcore::preemptions::HistoryIdentity::Known(
                    reverie::pmu_config::RcbMetric::ConditionalBranchesRetiredUserV1,
                )),
            )
            .with_chaos_timeslice(Some(recorded))
            .write_to_disk(&record)
            .unwrap();
            let args = crate::app::Args::try_parse_from([
                "hermit".to_owned(),
                "analyze".into(),
                "--prefix-search".into(),
                format!("--run1-preemptions={}", record.display()),
                format!("--continuation-timeslice={continuation}"),
                "--".into(),
                crate::trial_test_program().into(),
            ])
            .unwrap();
            let crate::app::Subcommand::Analyze(mut options) = args.command else {
                panic!("not analyze");
            };
            let prepared = options.prepare(&args.global);
            if admitted {
                prepared.unwrap();
                assert_eq!(
                    options.trial_max_timeslice().unwrap(),
                    NonZeroU64::new(recorded)
                );
            } else {
                let error = prepared.unwrap_err();
                assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
                assert!(
                    format!("{error:#}").contains(&format!(
                        "shorter than the run's --max-timeslice={recorded}"
                    )),
                    "{error:#}"
                );
            }
            assert!(
                options.tmp_dir.is_none(),
                "preflight must not create a workspace"
            );
        }
    }

    /// Every trial runs under the CPU profile `hermit run` admits for its
    /// run arguments, because the profile decides which instructions the
    /// guest executes. Trials start through `RunOpts::run`, which skips
    /// `main`'s admission, so an auto left in a trial reached the library
    /// launch, whose resolver reads declared needs alone: on a host that
    /// qualifies, `hermit run` recorded x86-64-v3 and analyze replayed the
    /// record as x86-64-v2, and the strict checkpoint refused a guest that
    /// had taken different libc branches. The program here declares
    /// nothing and names no interpreter, so only the host can decide auto,
    /// and whichever named profile it decides is the one `hermit run`
    /// presents. A named x86-64-v3 is admitted the same way, or refused
    /// by the host checks where this host cannot carry it. What this test
    /// can't do is tell admission from the launch resolver on a host
    /// whose answer is v2 either way, since it has to accept v2 or v3 to
    /// pass where the host doesn't qualify; that trials get the run's
    /// answer holds because they call the run's own
    /// `admit_cpu_profile`, and a guest-level case here would only buy
    /// host-dependent flakiness.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn trials_run_under_the_cpu_profile_hermit_run_admits() {
        use std::os::unix::fs::PermissionsExt as _;

        use detcore_model::cpu_profile::CpuProfile;
        use hermit::cpu_profile_admission::tests::isa_image;
        use hermit::cpu_profile_admission::tests::put;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("program");
        put(&program, &isa_image(None, None, false));
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prepare_on = |global: &[&str], run_args: &[&str], program: &Path| {
            let mut argv = vec!["hermit".to_owned()];
            argv.extend(global.iter().map(|arg| (*arg).to_owned()));
            argv.extend(["analyze".to_owned(), "--".to_owned()]);
            // The fixture lives under the test's temporary directory,
            // which Hermit's isolated /tmp would otherwise hide.
            argv.push("--tmp=/tmp".to_owned());
            argv.extend(run_args.iter().map(|arg| (*arg).to_owned()));
            argv.push(program.display().to_string());
            let args = crate::app::Args::try_parse_from(&argv).unwrap();
            let crate::app::Subcommand::Analyze(mut options) = args.command else {
                panic!("{argv:?} is not analyze")
            };
            options.prepare(&args.global)?;
            options.tmp_dir = Some(dir.path().to_path_buf());
            Ok::<_, anyhow::Error>(*options)
        };
        let prepare = |run_args: &[&str]| prepare_on(&[], run_args, &program);
        let trial_profile = |options: &AnalyzeOpts, name: &str| {
            let trial = RunData::new_baseline(options, name.to_owned()).unwrap();
            let config = &trial.runopts.det_opts.det_config;
            (
                config.cpu_profile,
                config.cpu_profile_host.clone(),
                trial.to_repro(),
            )
        };

        // Auto names a profile before any trial exists, binds the host
        // facts exactly where that profile is x86-64-v3, and every trial
        // and its reproducer carry the one choice.
        let options = prepare(&["--cpu-profile=auto"]).unwrap();
        let (profile, host, repro) = trial_profile(&options, "auto");
        assert!(
            matches!(profile, CpuProfile::X86_64V2 | CpuProfile::X86_64V3),
            "a trial kept {profile}, which the library launch would resolve \
             from declared needs alone"
        );
        assert_eq!(profile == CpuProfile::X86_64V3, host.is_some(), "{profile}");
        assert!(
            repro.contains(&format!("--cpu-profile={}", profile.name())),
            "{repro}"
        );
        let (again, again_host, _) = trial_profile(&options, "auto_again");
        assert_eq!((again, again_host), (profile, host));
        // A resume must find that CPU again, since the run arguments say
        // only auto and a check that can change between runs could decide
        // otherwise by then.
        let mut options = options;
        options.analyze_seed = Some(1);
        assert!(
            options
                .identity()
                .unwrap()
                .search
                .contains(&("--cpu-profile".to_owned(), profile.name().to_owned())),
            "the identity does not name {profile}"
        );

        // A named x86-64-v2 needs no qualification and stays as it is.
        let options = prepare(&["--cpu-profile=x86-64-v2"]).unwrap();
        let (profile, host, repro) = trial_profile(&options, "v2");
        assert_eq!((profile, host), (CpuProfile::X86_64V2, None));
        assert!(repro.contains("--cpu-profile=x86-64-v2"), "{repro}");

        // A named x86-64-v3 runs where this host qualifies. Where it does
        // not, the host checks refuse it by name before any trial, as they
        // refuse a `hermit run`; the trials no longer refuse it for being
        // a profile they cannot apply.
        match prepare(&["--cpu-profile=x86-64-v3"]) {
            Ok(options) => {
                let (profile, host, repro) = trial_profile(&options, "v3");
                assert_eq!(profile, CpuProfile::X86_64V3);
                assert!(host.is_some(), "v3 without its qualified host facts");
                assert!(repro.contains("--cpu-profile=x86-64-v3"), "{repro}");
            }
            Err(error) => {
                let message = format!("{error:#}");
                assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{message}");
                assert!(
                    message.contains("--cpu-profile x86-64-v3 refused")
                        && !message.contains("cannot apply"),
                    "{message}"
                );
            }
        }

        // Host CPUID still cannot reach a trial: trials record and replay
        // preemptions, and no such record binds the host's CPUID state.
        let error = prepare(&["--cpu-profile=host-no-rdrand"]).unwrap_err();
        let message = format!("{error:#}");
        assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{message}");
        assert!(
            message.contains("--cpu-profile host-no-rdrand"),
            "{message}"
        );

        // A backend that cannot carry x86-64-v3 gets x86-64-v2 from auto
        // whatever the host qualifies for, and a program that declares
        // x86-64-v3 is refused there by name before any trial, as a
        // `hermit run` of it is. Neither is guessed at a launch.
        let options = prepare_on(&["--backend=kvm"], &["--cpu-profile=auto"], &program).unwrap();
        assert_eq!(
            options
                .trial_cpu_profile
                .as_ref()
                .map(|admitted| admitted.profile()),
            Some(CpuProfile::X86_64V2)
        );
        let declaring = dir.path().join("declaring");
        put(&declaring, &isa_image(None, Some(0b111), false));
        std::fs::set_permissions(&declaring, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error =
            prepare_on(&["--backend=kvm"], &["--cpu-profile=auto"], &declaring).unwrap_err();
        let message = format!("{error:#}");
        assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{message}");
        assert!(
            message.contains("--cpu-profile x86-64-v3 refused") && message.contains("kvm"),
            "{message}"
        );
    }

    /// A resume proves it presents the CPU its journal did, host facts
    /// included. The journal key's reproducer carries only
    /// `--cpu-profile=x86-64-v3`, so identity is the one place that can
    /// catch a reboot that changed XCR0 or another qualifying host: the
    /// name stays while the leaf 0xD and XGETBV answers a guest reads
    /// change, and trials from the two invocations would not be
    /// comparable.
    #[test]
    fn a_resume_refuses_another_cpu_behind_the_same_profile_name() {
        use detcore_model::cpu_profile::CpuProfile;
        use detcore_model::cpu_profile::HostXstate;

        use crate::app::run::AdmittedCpuProfile;
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.analyze_seed = Some(1);
        let facts = HostXstate {
            vendor: [0x756e_6547, 0x4965_6e69, 0x6c65_746e],
            signature: 0x0009_06a6,
            xcr0: 0xe7,
            xsave_leaves: vec![[0, 0xe7, 2696, 2696, 0], [2, 256, 576, 0, 0]],
            xcomp_supp: 0xe7,
            xcomp_perm: 0xe7,
            xcomp_guest_perm: 0xe7,
            xfeature_max: 20,
            probe_cases: 1115,
            probe_forced_exit: true,
        };
        let identity = |options: &mut AnalyzeOpts, admitted: AdmittedCpuProfile| {
            options.trial_cpu_profile = Some(admitted);
            options.identity().unwrap()
        };
        let recorded = identity(
            &mut options,
            AdmittedCpuProfile::for_test(CpuProfile::X86_64V3, Some(facts.clone())),
        );

        // The same CPU again is the same analysis.
        let again = identity(
            &mut options,
            AdmittedCpuProfile::for_test(CpuProfile::X86_64V3, Some(facts.clone())),
        );
        assert_eq!(recorded.differences(&again), Vec::<String>::new());

        // XCR0 alone changing, under the same name, is another CPU.
        let mut rebooted = facts.clone();
        rebooted.xcr0 = 0x67;
        let rebooted = identity(
            &mut options,
            AdmittedCpuProfile::for_test(CpuProfile::X86_64V3, Some(rebooted)),
        );
        let differ = recorded.differences(&rebooted);
        assert_eq!(differ.len(), 1, "{differ:?}");
        assert!(differ[0].contains("--cpu-profile-host"), "{differ:?}");

        // So is another profile, as a flipped qualification decides.
        let v2 = identity(
            &mut options,
            AdmittedCpuProfile::for_test(CpuProfile::X86_64V2, None),
        );
        let differ = recorded.differences(&v2);
        assert!(
            differ.iter().any(|line| line.contains("--cpu-profile:")),
            "{differ:?}"
        );
        assert!(
            differ
                .iter()
                .any(|line| line.contains("--cpu-profile-host")),
            "{differ:?}"
        );
    }

    /// The search continues at the first timeslice whose endpoint trials
    /// differ: one at which the scheduler alone meets the target, or the
    /// whole schedule's replay misses it, is skipped. When every timeslice
    /// fails, the error names each, says what it showed, and what to do.
    #[test]
    fn the_prefix_search_continues_at_the_first_usable_timeslice() {
        let ns = |nanos: u64| NonZeroU64::new(nanos);
        let candidates = [ns(1_000), ns(200_000_000)];
        // At 1000 ns the scheduler alone already meets the target (a race
        // found only at a short timeslice); at 200 ms it does not.
        let mut trials = Vec::new();
        let chosen = choose_continuation(&candidates, 50, |prefix, timeslice| {
            trials.push((prefix, timeslice));
            Ok(prefix > 0 || timeslice == ns(1_000))
        })
        .unwrap();
        assert_eq!(chosen, ns(200_000_000));
        assert_eq!(
            trials,
            [(0, ns(1_000)), (0, ns(200_000_000)), (50, ns(200_000_000))]
        );
        assert_eq!(
            choose_continuation(&candidates, 50, |prefix, _| Ok(prefix > 0)).unwrap(),
            ns(1_000),
            "the first usable one wins"
        );

        let alone = choose_continuation(&candidates, 50, |_, _| Ok(true)).unwrap_err();
        // A completed analysis that names no event, not a failure.
        assert!(
            matches!(
                alone.downcast_ref::<AnalyzeVerdict>(),
                Some(AnalyzeVerdict::ReproducedWithoutSchedule { .. })
            ),
            "{alone:#}"
        );
        let message = alone.to_string();
        assert!(
            message.contains("the scheduler alone already meets the target criteria at a 1000 ns timeslice and at a 200000000 ns timeslice"),
            "{message}"
        );
        assert!(
            message.contains("prefix_round_001.repro") && message.contains("--run2-seed"),
            "{message}"
        );
        let replay = choose_continuation(&candidates, 50, |_, _| Ok(false)).unwrap_err();
        assert!(
            replay.to_string().contains(
                "at a 1000 ns timeslice replaying the whole target schedule misses the target"
            ),
            "{replay}"
        );
        assert!(replay.to_string().contains("--selfcheck"), "{replay}");
        assert_eq!(
            replay
                .downcast_ref::<AnalyzePrecondition>()
                .map(|precondition| precondition.class.name()),
            Some("no-prefix-continuation"),
            "{replay:#}"
        );
        assert_eq!(crate::app::failure_exit_code(&replay), 2);
        assert_eq!(
            crate::app::classify_failure(&replay),
            "HERMIT_ANALYZE_PRECONDITION class=no-prefix-continuation"
        );
    }

    /// A verdict that names no event is reported as a completed analysis:
    /// its report carries `"verdict": "reproduced_without_schedule"`, its reason and the
    /// explanation, and analyze exits as it does after naming an event (0, or
    /// `--success-exit-code`). `main.rs` never sees it as an error. Without
    /// timing settings in force no other trial runs. With them, a recording
    /// given with `--run1-preemptions` leaves them untried; otherwise the
    /// trial under their alternatives decides the cause, shown here with
    /// stand-ins for that trial.
    /// A trial under another timing setting drops the option, as
    /// `name=VALUE` or as `name VALUE`, from analyze's arguments and the run
    /// arguments before the guest command, and keeps the guest's own.
    #[test]
    fn a_trial_under_another_setting_drops_the_option() {
        let args = |list: &[&str]| -> Vec<String> { list.iter().map(|a| a.to_string()).collect() };
        assert_eq!(
            without_option(
                &args(&[
                    "--pipe-wake-latency=50000",
                    "--strict",
                    "--pipe-wake-latency",
                    "7",
                    "--pipe-wake-latency-extra=1",
                    "--",
                    "/bin/guest",
                    "--pipe-wake-latency=3",
                ]),
                "--pipe-wake-latency"
            ),
            args(&[
                "--strict",
                "--pipe-wake-latency-extra=1",
                "--",
                "/bin/guest",
                "--pipe-wake-latency=3",
            ])
        );
    }

    #[test]
    fn a_verdict_is_reported_and_ends_analyze_successfully() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.json");
        let verdict = AnalyzeVerdict::reproduced_without_schedule("reproduced without it.", None);
        let written = |status: anyhow::Result<ExitStatus>, expected: ExitStatus| {
            assert_eq!(status.unwrap(), expected);
            let text = std::fs::read_to_string(&report).unwrap();
            std::fs::remove_file(&report).unwrap();
            // One schema reads both kinds of report.
            let parsed: Report = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed.verdict, Verdict::ReproducedWithoutSchedule);
            assert_eq!(parsed.critical_event1, None);
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        let parse = |extra: &[&str], run_args: &[&str]| {
            let mut argv = vec![
                "analyze".to_string(),
                format!("--report-file={}", report.display()),
            ];
            argv.extend(extra.iter().map(|flag| flag.to_string()));
            argv.push("--".to_string());
            argv.extend(run_args.iter().map(|flag| flag.to_string()));
            argv.push("/bin/true".to_string());
            AnalyzeOpts::try_parse_from(argv).unwrap()
        };
        for (extra, status) in [
            (&[][..], ExitStatus::SUCCESS),
            (&["--success-exit-code=3"][..], ExitStatus::Exited(3)),
        ] {
            // Through the prefix search's end, as analyze reaches it.
            let options = parse(extra, &[]);
            let searched = Err(Error::new(verdict.clone()));
            assert_eq!(
                written(options.finish_prefix_search(searched), status),
                serde_json::json!({
                    "verdict": "reproduced_without_schedule",
                    "verdict_reason": {"cause": "scheduler_alone"},
                    "header": "reproduced without it.",
                    "additional_context": "",
                    "baseline_run": false,
                })
            );
        }

        // A recording fixes the settings, so no trial tries others.
        let recorded = parse(
            &["--run1-preemptions=/nonexistent.preempts"],
            &["--pipe-wake-latency=50000"],
        );
        let searched = Err(Error::new(verdict.clone()));
        let json = written(recorded.finish_prefix_search(searched), ExitStatus::SUCCESS);
        assert_eq!(
            json["verdict_reason"],
            serde_json::json!({
                "cause": "scheduler_alone",
                "timing_in_force": ["--pipe-wake-latency=50000"],
            })
        );
        let header = json["header"].as_str().unwrap();
        assert!(
            header.contains("was not tried: the failing run is a recording (--run1-preemptions)")
                && header.contains("A new failing run with no --pipe-wake-latency"),
            "{header}"
        );

        // Otherwise the trial without the setting decides the cause.
        let options = parse(&[], &["--pipe-wake-latency=50000"]);
        let trial = || "prefix_alternative_timing.repro".to_owned();
        let shown = options.with_timing_tried(verdict.clone(), |timing, continuation| {
            assert_eq!(timing.len(), 1);
            assert_eq!(timing[0].drops, "--pipe-wake-latency");
            assert_eq!(continuation, None);
            AlternativeTiming::Missed { trial: trial() }
        });
        let json = written(options.write_verdict_and_exit(&shown), ExitStatus::SUCCESS);
        assert_eq!(
            json["verdict_reason"],
            serde_json::json!({
                "cause": "timing_semantics",
                "options": ["--pipe-wake-latency=50000"],
                "alternatives": ["no --pipe-wake-latency"],
                "trial": "prefix_alternative_timing.repro",
            })
        );
        assert!(
            json["header"]
                .as_str()
                .unwrap()
                .contains("meets the target because of --pipe-wake-latency=50000"),
            "{json}"
        );
        let met = options.with_timing_tried(verdict.clone(), |_, _| AlternativeTiming::Met {
            trial: trial(),
        });
        assert_eq!(
            serde_json::to_value(met.reason()).unwrap(),
            serde_json::json!({
                "cause": "scheduler_alone",
                "timing_in_force": ["--pipe-wake-latency=50000"],
            })
        );

        // A trial that did not complete supplies no outcome: the verdict
        // keeps the cause the search established, makes no claim about the
        // settings and says why the trial was not tried, with its error and
        // the class `hermit run` reports for it.
        let stopped = options.with_timing_tried(verdict.clone(), |timing, _| {
            options.try_alternative_timing_with(timing, |_, _| Err(Error::new(RunTimeoutMarker)))
        });
        let json = written(
            options.write_verdict_and_exit(&stopped),
            ExitStatus::SUCCESS,
        );
        assert_eq!(
            json["verdict_reason"],
            serde_json::json!({
                "cause": "scheduler_alone",
                "timing_in_force": ["--pipe-wake-latency=50000"],
            })
        );
        let header = json["header"].as_str().unwrap();
        assert!(
            header.contains(
                "was not tried: the trial with them (prefix_alternative_timing.repro in the \
                 workspace) was stopped by its bound: "
            ) && header.contains("(HERMIT_RUN_TIMEOUT class=run-timeout)")
                && !header.contains("because of"),
            "{header}"
        );

        // Any other end of the search ends the analysis, writing no report.
        let options = AnalyzeOpts::try_parse_from([
            "analyze".to_string(),
            format!("--report-file={}", report.display()),
            "--".to_string(),
            "/bin/true".to_string(),
        ])
        .unwrap();
        let other = options
            .finish_prefix_search(Err(
                AnalyzePrecondition::no_prefix_continuation("none").into()
            ))
            .unwrap_err();
        assert!(
            other.downcast_ref::<AnalyzePrecondition>().is_some(),
            "{other:#}"
        );
        assert!(!report.exists());
        assert_eq!(
            verdict.class_line(),
            "HERMIT_ANALYZE_VERDICT class=reproduced-without-schedule"
        );
    }

    /// The trial under the alternative timing runs without the settings it
    /// drops, and its end decides the cause: missed shows the settings cause
    /// the outcome, met shows they do not, and an unfinished (bound or
    /// refused) or failed trial shows nothing; the verdict then names its
    /// error and class.
    #[test]
    fn the_alternative_timing_trial_decides_the_cause_by_how_it_ends() {
        let options = AnalyzeOpts::try_parse_from([
            "analyze",
            "--run-arg=--scheduler-turn-cost=10000",
            "--",
            "--pipe-wake-latency=50000",
            "/bin/true",
        ])
        .unwrap();
        let timing = options.continuation_timing();
        assert_eq!(
            timing.iter().map(|t| t.option.as_str()).collect::<Vec<_>>(),
            ["--pipe-wake-latency=50000", "--scheduler-turn-cost=10000"]
        );
        // How the trial ends, and what the cause must then be.
        type Case = (anyhow::Result<bool>, fn(&AlternativeTiming) -> bool);
        let cases: [Case; 6] = [
            (
                Ok(false),
                |t| matches!(t, AlternativeTiming::Missed { trial } if trial == "prefix_alternative_timing.repro"),
            ),
            (Ok(true), |t| matches!(t, AlternativeTiming::Met { .. })),
            // A trial that did not complete is not tried, and the verdict
            // names its stop or failure: the error and its class.
            (
                Err(anyhow::Error::new(RunTimeoutMarker)),
                |t| matches!(t, AlternativeTiming::Untried { why } if why.starts_with("the trial with them (prefix_alternative_timing.repro in the workspace) was stopped by its bound: ") && why.ends_with("(HERMIT_RUN_TIMEOUT class=run-timeout)")),
            ),
            (
                Err(anyhow::Error::new(LogCapExceeded)),
                |t| matches!(t, AlternativeTiming::Untried { why } if why.contains("was stopped by its bound: ") && why.ends_with("(HERMIT_LOG_CAP class=log-cap)")),
            ),
            (
                Err(anyhow::Error::new(PolicyRefusal)),
                |t| matches!(t, AlternativeTiming::Untried { why } if why.contains("was refused by Hermit: ") && why.ends_with("(HERMIT_POLICY_REFUSAL class=policy-refusal)")),
            ),
            (
                Err(anyhow::anyhow!("no such binary")),
                |t| matches!(t, AlternativeTiming::Untried { why } if why.contains("failed: no such binary (HERMIT_INTERNAL_FAILURE class=cli-error)")),
            ),
        ];
        // An explicit turn cost equal to the default charge is no setting.
        let default_cost = AnalyzeOpts::try_parse_from([
            "analyze",
            "--run-arg=--scheduler-turn-cost=500000",
            "--",
            "/bin/true",
        ])
        .unwrap();
        assert_eq!(default_cost.continuation_timing(), Vec::new());
        for (end, expected) in cases {
            let tried = options.try_alternative_timing_with(&timing, |alternative, runname| {
                assert_eq!(runname, "prefix_alternative_timing");
                let args: Vec<&String> = alternative
                    .run_arg
                    .iter()
                    .chain(&alternative.run_args)
                    .collect();
                assert!(
                    args.iter()
                        .all(|arg| !arg.starts_with("--pipe-wake-latency")
                            && !arg.starts_with("--scheduler-turn-cost")),
                    "{args:?}"
                );
                assert_eq!(alternative.continuation_timing(), Vec::new());
                end
            });
            assert!(expected(&tried), "{tried:?}");
        }
    }

    /// A first run that misses the target ends the analysis without --search,
    /// an input that gives it no target run (exit 2, `target-not-reproduced`),
    /// and searches with it.
    #[test]
    fn a_first_run_that_misses_ends_the_analysis_or_searches() {
        let options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        let mut searched = false;
        let error = options
            .after_a_first_run_that_missed(|| {
                searched = true;
                bail!("searched")
            })
            .err()
            .unwrap();
        assert!(!searched);
        assert_eq!(crate::app::failure_exit_code(&error), 2, "{error:#}");
        assert_eq!(
            crate::app::classify_failure(&error),
            "HERMIT_ANALYZE_PRECONDITION class=target-not-reproduced"
        );
        assert!(error.to_string().contains("Try --search"), "{error}");

        let options =
            AnalyzeOpts::try_parse_from(["analyze", "--search", "--", "/bin/true"]).unwrap();
        let error = options
            .after_a_first_run_that_missed(|| bail!("searched"))
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "searched");
    }

    /// Both of the bisection's ends that establish no exact one-swap pair of
    /// schedules with opposite outcomes send analyze to attempt a prefix
    /// search; other ends do not. An
    /// endpoint of analyze's own that did not reproduce is pointed at replay.
    #[test]
    fn bisection_ends_are_answered_by_their_kind() {
        for swaps_left in [0, 1] {
            assert!(no_swap_separates(&Error::new(NoSingleSwap {
                unshared_events: 2,
                swaps_left,
                trimmed_failing_passed: false,
            })));
        }
        assert!(!no_swap_separates(&Error::new(
            AnalyzePrecondition::target_not_reproduced("no")
        )));

        for precondition in [
            AnalyzePrecondition::target_not_reproduced("the failing endpoint did not."),
            AnalyzePrecondition::baseline_not_reproduced("the passing endpoint did not."),
        ] {
            let class = precondition.class;
            let pointed = point_endpoint_misses_at_replay(precondition.into());
            let pointed_precondition = pointed.downcast_ref::<AnalyzePrecondition>().unwrap();
            assert_eq!(pointed_precondition.class, class);
            let message = pointed.to_string();
            assert!(
                message.contains("--selfcheck") && message.contains("hermit host-capabilities"),
                "{message}"
            );
        }
        let other = point_endpoint_misses_at_replay(anyhow::anyhow!("other"));
        assert_eq!(other.to_string(), "other");
    }

    /// Analyze's own bisection goes on to a prefix search when no swap
    /// separates its endpoints, and an endpoint that did not reproduce ends it
    /// pointed at replay: --selfcheck and `hermit host-capabilities`, with the
    /// class kept (exit 2). Other errors pass through unchanged.
    #[test]
    fn analyze_own_bisection_points_endpoint_misses_at_replay() {
        let separable = own_bisection_end(Err(Error::new(NoSingleSwap {
            unshared_events: 1,
            swaps_left: 0,
            trimmed_failing_passed: false,
        })));
        assert!(matches!(separable, Ok(OwnBisectionEnd::SearchPrefixes(_))));
        for (precondition, class) in [
            (
                AnalyzePrecondition::target_not_reproduced(
                    "the failing schedule endpoint did not reproduce the target failure",
                ),
                "target-not-reproduced",
            ),
            (
                AnalyzePrecondition::baseline_not_reproduced(
                    "the passing schedule endpoint did not reproduce a passing outcome",
                ),
                "baseline-not-reproduced",
            ),
        ] {
            let Err(error) = own_bisection_end(Err(precondition.into())) else {
                panic!("an endpoint miss ended no analysis")
            };
            let message = error.to_string();
            assert!(
                message.contains("--selfcheck") && message.contains("`hermit host-capabilities`"),
                "{message}"
            );
            assert_eq!(crate::app::failure_exit_code(&error), 2);
            assert_eq!(
                crate::app::classify_failure(&error),
                format!("HERMIT_ANALYZE_PRECONDITION class={class}")
            );
        }
        let Err(other) = own_bisection_end(Err(anyhow::anyhow!("other"))) else {
            panic!("an error ended no analysis")
        };
        assert_eq!(other.to_string(), "other");
    }

    /// --selfcheck's differences are replay not reproducing, Hermit's or the
    /// host's: exit 125 with `class=replay-not-reproducible`, never an input
    /// analyze cannot use. The first difference found is reported.
    #[test]
    fn a_selfcheck_difference_is_replay_not_reproducing() {
        assert!(selfcheck_conclusion(true, true, || Ok(())).is_ok());
        for (matched, logs, fixed_point, expected) in [
            (false, true, true, "second run did not"),
            (true, false, true, "Log differences found"),
            (true, true, false, "no fixed point"),
        ] {
            let error = selfcheck_conclusion(matched, logs, || {
                if fixed_point {
                    Ok(())
                } else {
                    Err("no fixed point".to_string())
                }
            })
            .unwrap_err();
            assert!(
                error.to_string().contains(expected)
                    && error.to_string().contains("hermit host-capabilities"),
                "{error}"
            );
            assert_eq!(crate::app::failure_exit_code(&error), 125);
            assert_eq!(
                crate::app::classify_failure(&error),
                "HERMIT_INTERNAL_FAILURE class=replay-not-reproducible"
            );
        }
    }

    /// `--success-exit-code` refuses the statuses that already mean something
    /// for analyze, and values that are not exit statuses, naming why.
    #[test]
    fn a_success_exit_code_that_means_something_else_is_refused() {
        for code in ["2", "120", "122", "125", "127"] {
            let error = AnalyzeOpts::try_parse_from([
                "analyze",
                "--success-exit-code",
                code,
                "--",
                "/bin/true",
            ])
            .unwrap_err()
            .to_string();
            assert!(
                error.contains(&format!("{code} is")) && error.contains("could not be told apart"),
                "{code}: {error}"
            );
        }
        // Linux keeps the low 8 bits: these would exit 2, 122, 2, 122, 0 and
        // 255, so they are refused as not being exit statuses at all.
        for (code, exits) in [
            ("258", 2),
            ("378", 122),
            ("-254", 2),
            ("-134", 122),
            ("256", 0),
            ("-1", 255),
        ] {
            let flag = format!("--success-exit-code={code}");
            let error = AnalyzeOpts::try_parse_from(["analyze", flag.as_str(), "--", "/bin/true"])
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!(
                    "{code} is not an exit status: a process exits with the low 8 bits of the \
                     value it passes, 0 to 255, so a process exiting with {code} exits {exits}"
                )),
                "{code}: {error}"
            );
        }
        for code in ["0", "1", "3", "119", "128", "255"] {
            let options = AnalyzeOpts::try_parse_from([
                "analyze",
                "--success-exit-code",
                code,
                "--",
                "/bin/true",
            ])
            .unwrap();
            assert_eq!(options.success_exit_code, Some(code.parse().unwrap()));
        }
    }

    /// Prefix outcomes need not be monotone. A guest whose thread B stores 2
    /// twice and whose thread A stores 1 once, printing the final value, can
    /// meet a target of "2" with none and all of the schedule replayed, yet
    /// miss it at a cut between B's stores. The endpoint trials of such a
    /// schedule try only the empty prefix, so when it meets the target at
    /// every continuation the error states that observation (there is no miss
    /// to bisect against) and claims nothing about the prefixes no trial ran.
    /// Where the endpoints differ, interior flips do not matter: the search
    /// still ends on an adjacent pair whose outcomes differ.
    #[test]
    fn an_empty_prefix_that_meets_the_target_claims_nothing_about_longer_ones() {
        let ns = |nanos: u64| NonZeroU64::new(nanos);
        let candidates = [ns(1_000), ns(200_000_000)];
        let len = 50;
        // Met with 0 and with all 50 events replayed, missed for 20 to 29.
        let interior_flip = |prefix: usize| !(20..30).contains(&prefix);
        let mut trials = Vec::new();
        let error = choose_continuation(&candidates, len, |prefix, timeslice| {
            trials.push((prefix, timeslice));
            Ok(interior_flip(prefix))
        })
        .unwrap_err();
        assert_eq!(
            trials,
            [(0, ns(1_000)), (0, ns(200_000_000))],
            "only the empty prefix runs at each continuation"
        );
        let message = error.to_string();
        for claim in ["decides the outcome", "does not depend on a chaos decision"] {
            assert!(
                !message.contains(claim),
                "one trial per continuation cannot establish {claim:?}: {message}"
            );
        }
        for observed in [
            "no continuation gives the prefix search a miss to bisect against",
            "replaying none of the target schedule and then scheduling without chaos, the \
             scheduler alone already meets the target criteria at a 1000 ns timeslice and at a \
             200000000 ns timeslice",
            "a longer prefix may still miss the target",
            "prefix_round_001.repro",
            "pass --continuation-timeslice",
            "--run2-seed",
        ] {
            assert!(message.contains(observed), "no {observed:?}: {message}");
        }

        // Missed with none replayed, met with all; flips inside (met for 10 to
        // 19, missed for 20 to 29). The search ends at one of the flips.
        let flips = |prefix: usize| prefix >= 10 && !(20..30).contains(&prefix);
        assert_eq!(
            choose_continuation(&candidates, len, |prefix, _| Ok(flips(prefix))).unwrap(),
            ns(1_000)
        );
        let passing = search_prefix_boundary(len, |prefix| Ok(flips(prefix))).unwrap();
        assert!(
            !flips(passing) && flips(passing + 1),
            "prefixes of {passing} and {} events",
            passing + 1
        );
    }

    /// Only a criterion the run misses is reported. Before, `--verbose` printed "Mismatch for stderr pattern"
    /// for every run, right before saying that the stderr matched.
    #[test]
    fn only_the_criteria_a_run_misses_are_reported() {
        let options = AnalyzeOpts::try_parse_from([
            "analyze",
            "--target-stderr=double-close",
            "--target-stdout=^$",
            "--",
            "/bin/true",
        ])
        .unwrap();
        let output = |stdout: &str, stderr: &str, code: i32| Output {
            status: ExitStatus::Exited(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };
        let met = output("", "fdsan: double-close of fd 5\n", 1);
        assert!(options.criteria_misses(&met).is_empty());
        assert!(options.output_matches(&met));

        let missed = options.criteria_misses(&output("ok\n", "all good\n", 0));
        assert_eq!(missed.len(), 3, "{missed:?}");
        assert_eq!(missed[0], "Mismatch for stdout pattern ^$");
        assert_eq!(missed[1], "Mismatch for stderr pattern double-close");
        assert!(missed[2].contains("Exit code 0 is not what we're looking for"));
    }

    fn events(tids: &[i32]) -> Vec<SchedEvent> {
        tids.iter()
            .map(|&tid| SchedEvent::branches(DetTid::from_raw(tid), 10))
            .collect()
    }

    /// A replay leaves its schedule at the first event that differs from the
    /// schedule's as the scheduler compares them when it takes a stack
    /// (another thread, operation or instruction pointer, but not another
    /// count), or where it ends; only the events up to the critical pair
    /// count.
    #[test]
    fn a_replay_leaves_its_schedule_at_the_first_other_event() {
        let requested = events(&[3, 5, 3, 5, 7]);
        assert_eq!(departure(&requested, &events(&[3, 5, 3, 5, 7]), 5), None);
        let mut other_count = events(&[3, 5, 3, 5, 7]);
        other_count[2].count = 99;
        assert_eq!(departure(&requested, &other_count, 5), None);
        let realized = events(&[3, 5, 9, 5, 7]);
        assert_eq!(
            departure(&requested, &realized, 5),
            Some(Departure::OtherEvent {
                index: 2,
                expected: requested[2].clone(),
                ran: realized[2].clone(),
            })
        );
        let mut other_op = requested.clone();
        other_op[1] = SchedEvent::syscall(
            DetTid::from_raw(5),
            reverie::syscalls::Sysno::write,
            detcore_model::schedule::SyscallPhase::Posthook,
        );
        assert!(matches!(
            departure(&requested, &other_op, 5),
            Some(Departure::OtherEvent { index: 1, .. })
        ));
        assert_eq!(departure(&requested, &events(&[3, 5, 3, 5, 9]), 4), None);
        assert_eq!(
            departure(&requested, &events(&[3, 5]), 5),
            Some(Departure::Ended { events: 2 })
        );
    }

    /// An unrecorded RIP is a wildcard, not a departure. This classification
    /// determines which replay supplies the report's stack, not just wording.
    #[test]
    fn recorded_rip_wildcards_preserve_the_replays_stack_source() {
        let tid = DetTid::from_raw;
        for (start, end, observed_start, observed_end) in [
            (None, None, Some(0x1000), None),
            (None, None, None, Some(0x2000)),
            (None, None, Some(0x1000), Some(0x2000)),
            (Some(0x1000), None, Some(0x1000), Some(0x2000)),
            (None, Some(0x2000), Some(0x1000), Some(0x2000)),
        ] {
            let mut requested = events(&[3, 5]);
            requested[0].start_rip = start.and_then(std::num::NonZeroUsize::new);
            requested[0].end_rip = end.and_then(std::num::NonZeroUsize::new);
            let mut observed = requested.clone();
            observed[0].start_rip = observed_start.and_then(std::num::NonZeroUsize::new);
            observed[0].end_rip = observed_end.and_then(std::num::NonZeroUsize::new);
            observed[0].count = 99;
            let left_schedule = departure(&requested, &observed, 2);
            assert_eq!(
                left_schedule, None,
                "extra unrecorded RIP information is not a departure"
            );
            let baseline = StackReplay {
                met_target: false,
                stacks: [
                    Some(timing_report_stack(3, 0x31)),
                    Some(timing_report_stack(5, 0x51)),
                ],
                left_schedule,
                ran: [Some(tid(3)), Some(tid(5))],
                traced: None,
            };
            let target = StackReplay {
                met_target: true,
                stacks: [
                    Some(timing_report_stack(5, 0x52)),
                    Some(timing_report_stack(3, 0x32)),
                ],
                left_schedule: None,
                ran: [Some(tid(5)), Some(tid(3))],
                traced: None,
            };
            assert_eq!(
                merge_stacks(&baseline, &target, 1, [tid(3), tid(5)]),
                [
                    Some((
                        timing_report_stack(3, 0x31),
                        "the baseline replay".to_owned()
                    )),
                    Some((
                        timing_report_stack(5, 0x51),
                        "the baseline replay".to_owned()
                    )),
                ]
            );
        }
        let mut requested = events(&[3, 5]);
        requested[0].start_rip = std::num::NonZeroUsize::new(0x1000);
        requested[0].end_rip = std::num::NonZeroUsize::new(0x2000);
        assert_eq!(departure(&requested, &requested, 2), None);
        for (start, end) in [
            (None, Some(0x2000)),
            (Some(0x1001), Some(0x2000)),
            (Some(0x1000), None),
            (Some(0x1000), Some(0x2001)),
        ] {
            let mut observed = requested.clone();
            observed[0].start_rip = start.and_then(std::num::NonZeroUsize::new);
            observed[0].end_rip = end.and_then(std::num::NonZeroUsize::new);
            assert_eq!(
                departure(&requested, &observed, 2),
                Some(Departure::OtherEvent {
                    index: 0,
                    expected: requested[0].clone(),
                    ran: observed[0].clone(),
                }),
                "a specified RIP must still be present and equal"
            );
        }
        for other in [
            SchedEvent::branches(tid(7), 10),
            SchedEvent::syscall(
                tid(3),
                reverie::syscalls::Sysno::write,
                detcore_model::schedule::SyscallPhase::Posthook,
            ),
        ] {
            let requested = events(&[3, 5]);
            let observed = vec![other.clone(), requested[1].clone()];
            assert_eq!(
                departure(&requested, &observed, 2),
                Some(Departure::OtherEvent {
                    index: 0,
                    expected: requested[0].clone(),
                    ran: other,
                }),
                "wildcard RIPs do not excuse a changed thread or operation"
            );
        }
    }

    /// A stack either replay captured is reported, in the passing order, with
    /// the replay it came from: the target replay's events #index - 1 and
    /// #index are the passing schedule's #index and #index - 1. A replay that
    /// followed its schedule through the operation is preferred; a stack from
    /// one that did not is kept only if that replay ran the operation's
    /// thread there, and is said to be possibly another occurrence. One
    /// neither gives says where each replay left its schedule. Before, a
    /// baseline replay that left its schedule early reported both stacks as
    /// unavailable, without a reason.
    #[test]
    fn each_racing_stack_comes_from_a_replay_that_reached_it() {
        let tid = DetTid::from_raw;
        let on = |thread: i32, name: &str| -> PrettyBacktrace {
            serde_json::from_value(serde_json::json!({
                "thread_id": thread, "thread_name": name, "frames": []
            }))
            .unwrap()
        };
        let replay = |stacks, left_schedule, ran| StackReplay {
            met_target: false,
            stacks,
            left_schedule,
            ran,
            traced: None,
        };
        // The passing schedule runs thread 5's read at #1093, then thread 7's
        // close at #1094; the failing one the other way round.
        let threads = [tid(5), tid(7)];
        let left = Some(Departure::OtherEvent {
            index: 735,
            expected: SchedEvent::branches(tid(5), 10),
            ran: SchedEvent::branches(tid(9), 10),
        });
        let baseline = replay([None, None], left.clone(), [Some(tid(9)), Some(tid(9))]);
        let target = replay(
            [Some(on(7, "close")), None],
            None,
            [Some(tid(7)), Some(tid(5))],
        );
        let [first, second] = merge_stacks(&baseline, &target, 1094, threads);
        assert_eq!(first, None);
        assert_eq!(
            second,
            Some((on(7, "close"), "the target replay".to_owned())),
            "the target's first is the passing second"
        );

        let ended = StackReplay {
            left_schedule: Some(Departure::Ended { events: 1093 }),
            ..target
        };
        let reason = missing_stack_reason("stack1", (1093, 1094), &baseline, &ended);
        assert!(
            reason.contains("The baseline replay left its schedule: it ran (tid9 cnt=10 Branch) at event #735, where the schedule has (tid5 cnt=10 Branch); the target replay left its schedule: it ended after 1093 events."),
            "{reason}"
        );
        assert!(reason.contains("--selfcheck"), "{reason}");
        let followed_without = replay([None, None], None, [Some(tid(7)), Some(tid(5))]);
        let reason = missing_stack_reason("stack1", (1093, 1094), &baseline, &followed_without);
        assert!(
            reason.contains("the target replay followed its schedule through event #1094, but left no readable stack there"),
            "{reason}"
        );
        let ended_early = replay(
            [None, None],
            Some(Departure::Ended { events: 1000 }),
            [None, None],
        );

        // The baseline replay took its stacks but left its schedule first:
        // the target replay, which followed its own, is preferred.
        let early = replay(
            [Some(on(5, "early-read")), Some(on(9, "early-write"))],
            left,
            [Some(tid(5)), Some(tid(9))],
        );
        let followed = replay(
            [Some(on(7, "close")), Some(on(5, "read"))],
            None,
            [Some(tid(7)), Some(tid(5))],
        );
        assert_eq!(
            merge_stacks(&early, &followed, 1094, threads),
            [
                Some((on(5, "read"), "the target replay".to_owned())),
                Some((on(7, "close"), "the target replay".to_owned())),
            ]
        );
        // With no replay that followed its schedule, a stack taken on the
        // operation's thread is kept with a caveat; one taken on another
        // thread (thread 9 where the schedule has thread 7) is left out.
        let [read, close] = merge_stacks(&early, &ended_early, 1094, threads);
        let (read, source) = read.unwrap();
        assert_eq!(read, on(5, "early-read"));
        assert!(source.contains("may be another occurrence"), "{source}");
        assert_eq!(close, None);
        // A replay that left its schedule before the pair keeps a stack it
        // took on the operation's thread.
        let left_with = replay(
            [Some(on(7, "close")), Some(on(9, "other"))],
            Some(Departure::Ended { events: 1000 }),
            [None, None],
        );
        let [read, close] = merge_stacks(&baseline, &left_with, 1094, threads);
        assert_eq!(read, None);
        assert_eq!(close.unwrap().0, on(7, "close"));

        let both = replay(
            [Some(on(5, "read")), Some(on(7, "close"))],
            None,
            [Some(tid(5)), Some(tid(7))],
        );
        assert_eq!(
            merge_stacks(&both, &followed, 1094, threads).map(|stack| stack.unwrap().1),
            ["the baseline replay", "the baseline replay"],
            "the baseline replay's own stacks come first"
        );
    }

    /// The final target schedule meets the criteria with another failure
    /// when the line its output pattern matches differs from the target
    /// run's; output the pattern does not match, which can differ with the
    /// interleaving, and line endings around the match are not compared.
    #[test]
    fn a_target_replay_with_another_failure_than_the_target_run_is_named() {
        let workspace = tempfile::tempdir().unwrap();
        let (target, replay) = (
            workspace.path().join("run1_target"),
            workspace.path().join("final_target_for_stacktraces"),
        );
        let pattern = Regex::new("fdsan: ").unwrap();
        let compare = |target_stderr: &str, replay_stderr: &str| {
            std::fs::write(target.with_extension("stderr"), target_stderr).unwrap();
            std::fs::write(replay.with_extension("stderr"), replay_stderr).unwrap();
            changed_output(
                &target,
                &replay,
                [("stdout", None), ("stderr", Some(&pattern))],
            )
        };
        assert_eq!(
            compare(
                "start\nfdsan: double-close\n",
                "other start\nfdsan: double-close"
            ),
            None
        );
        assert_eq!(compare("x\n\n", "x\n"), None, "no match, no comparison");
        let change = compare(
            "start\nfdsan: double-close\n",
            "start\nfdsan: failed to exchange ownership\n",
        )
        .unwrap();
        assert!(
            change.contains("the stderr line that --target-stderr matches is \"fdsan: failed to exchange ownership\", where the target run's is \"fdsan: double-close\""),
            "{change}"
        );
        assert!(change.contains("narrow --target-stderr"), "{change}");
        assert_eq!(
            changed_output(
                &workspace.path().join("absent"),
                &replay,
                [("stdout", None), ("stderr", Some(&pattern))],
            ),
            None,
            "no target run output (hermit bisect): no comparison"
        );
    }

    /// `--minimize`'s baseline knock-out removes a real intervention each
    /// time: the latest priority change, then whole threads, never a thread
    /// left at the default priority (which would change nothing), and gives
    /// up when none is left. Before, the records later knock-outs start
    /// from (recorded runs) named every thread, and once no priority change
    /// was left a knock-out could remove one of those, changing nothing.
    #[test]
    fn the_baseline_knock_out_removes_a_real_intervention_until_none_is_left() {
        use std::collections::BTreeMap;

        use detcore::types::LogicalTime;
        let at = LogicalTime::from_nanos;
        let record = PreemptionRecord::from_vecs(&BTreeMap::from([
            (DetTid::from_raw(3), vec![(at(0), 4923), (at(500), 1200)]),
            (DetTid::from_raw(5), vec![(at(0), 352)]),
            (DetTid::from_raw(9), vec![]),
        ]));
        let threads = |record: &PreemptionRecord| -> Vec<u32> {
            record
                .extract_all()
                .keys()
                .map(|tid| tid.as_raw() as u32)
                .collect()
        };
        let first = knock_out_latest(&record).unwrap();
        assert_eq!(threads(&first), [3, 5], "thread 9 had nothing to knock out");
        assert_ne!(
            first,
            record.without_default_threads(),
            "the knock-out changed the record"
        );
        let mut knocked = first;
        let mut steps = 1;
        while let Some(next) = knock_out_latest(&knocked) {
            assert!(!threads(&next).contains(&9));
            knocked = next;
            steps += 1;
            assert!(steps < 10, "the knock-outs do not end");
        }
        assert_eq!(
            threads(&knocked.without_default_threads()),
            Vec::<u32>::new()
        );
    }

    /// `--minimize`'s baseline search knocks out one more intervention of the
    /// record it last replayed each time, until a replay misses the target or
    /// none is left; it never starts again from a run's own recording, which
    /// holds more priority changes than it replayed. Before, a target whose
    /// replays kept meeting the target knocked out chaos's own changes
    /// without end.
    #[test]
    fn the_baseline_search_knocks_out_the_replayed_record_until_a_replay_misses() {
        use std::collections::BTreeMap;

        use detcore::types::LogicalTime;
        let at = LogicalTime::from_nanos;
        let record = PreemptionRecord::from_vecs(&BTreeMap::from([
            (DetTid::from_raw(3), vec![(at(0), 4923), (at(500), 1200)]),
            (DetTid::from_raw(5), vec![(at(0), 352)]),
        ]));
        let mut replayed = Vec::new();
        let missed = knock_out_until_missed(record.clone(), |attempt, knocked_out| {
            replayed.push(knocked_out.clone());
            Ok((attempt == 2).then_some(attempt))
        })
        .unwrap();
        assert_eq!(missed, 2);
        assert_eq!(replayed[0], knock_out_latest(&record).unwrap());
        assert_eq!(replayed[1], knock_out_latest(&replayed[0]).unwrap());

        let mut attempts = 0;
        let error = knock_out_until_missed(record, |_, _| {
            attempts += 1;
            Ok(None::<()>)
        })
        .unwrap_err();
        assert!(
            error.downcast_ref::<NothingToKnockOut>().is_some(),
            "{error:#}"
        );
        assert!(
            attempts == 3,
            "{attempts} knock-outs for three interventions"
        );
    }

    /// --minimize keeps the observed record and writes normalization only
    /// for reading. Its timing report must still reject an opposite-outcome
    /// slice-end replay before using that replay's diagnostic stack.
    #[test]
    fn minimized_timing_reports_check_slice_end_outcomes_on_the_original_record() {
        use std::collections::BTreeMap;

        use detcore::types::LogicalTime;

        let dir = tempfile::tempdir().unwrap();
        // The default search can fall back to prefix analysis after minimization.
        let mut options =
            AnalyzeOpts::try_parse_from(["analyze", "--minimize", "--", "/bin/true"]).unwrap();
        options.tmp_dir = Some(dir.path().to_path_buf());
        let with = events(&[5, 3, 3, 3, 7, 5]);
        let without = events(&[5, 3, 3, 5, 7]);
        let record = PreemptionRecord::from_vecs(&BTreeMap::from([
            (
                DetTid::from_raw(3),
                vec![(LogicalTime::from_nanos(0), 4923)],
            ),
            (DetTid::from_raw(5), vec![(LogicalTime::from_nanos(0), 352)]),
            (
                DetTid::from_raw(7),
                vec![(LogicalTime::from_nanos(0), 8111)],
            ),
        ]))
        .with_schedule(with.clone())
        .unwrap();
        let recorded_path = dir.path().join("minimized.preempts");
        record.write_to_disk(&recorded_path).unwrap();
        let runopts =
            crate::app::run::RunOpts::try_parse_from(["hermit-run", "/bin/true"]).unwrap();
        let mut minimized = RunData::from_minimize_output(
            &options,
            "minimized".to_owned(),
            runopts,
            record.clone(),
            recorded_path.clone(),
            dir.path().join("minimized.log"),
        );
        let (normalized_path, normalized) = minimized.write_normalized_preempts();
        assert_ne!(
            normalized.as_vecs(),
            record.as_vecs(),
            "normalization changes priorities"
        );
        assert_ne!(normalized_path, recorded_path);
        assert_eq!(minimized.preempts_path_out(), recorded_path.as_path());
        assert_eq!(minimized.preempts_out(), &record);
        let mut endpoint = options.save_final_target_sched_events(minimized).unwrap();
        let target = endpoint.preempts_out().clone();
        assert_eq!(
            target, record,
            "the report starts from the record that met the target"
        );
        fn timing_report_stack(thread: i32, ip: u64) -> PrettyBacktrace {
            serde_json::from_value(serde_json::json!({
                "thread_id": thread,
                "thread_name": null,
                "frames": [{
                    "frame": { "ip": ip, "is_signal": false },
                    "symbol": null,
                    "locations": []
                }]
            }))
            .unwrap()
        }

        let deciding = Some(timing_report_stack(3, 0x20));
        for (target_met, baseline_met, contradicted) in [
            (true, false, None),
            (false, false, Some("final_target_slice_end_for_stacktraces")),
            (true, true, Some("final_baseline_slice_end_for_stacktraces")),
        ] {
            let result = options.report_timing_decision_with(
                &target,
                1,
                NonZeroU64::new(200_000_000),
                (true, &deciding),
                (
                    &without,
                    Path::new("final_baseline_schedule.preempts"),
                    &mut None,
                ),
                (
                    |seen, len| {
                        assert_eq!(seen, &record);
                        assert_eq!(len, 2);
                        Ok((
                            CompletedScheduleTrial {
                                target_met: true,
                                schedule: with.clone(),
                            },
                            PathBuf::from("final_target_schedule.preempts"),
                            None,
                        ))
                    },
                    |runname, variant, len, position| {
                        assert_eq!(variant.as_vecs(), record.as_vecs());
                        assert_ne!(variant.as_vecs(), normalized.as_vecs());
                        let (expected, end, met, ip, thread) = match runname {
                            "final_target_next_for_stacktraces" => (&with, 4, true, 0x10, 7),
                            "final_baseline_next_for_stacktraces" => (&without, 3, false, 0x10, 5),
                            "final_target_slice_end_for_stacktraces" => {
                                (&with, 3, target_met, 0x30, 3)
                            }
                            "final_baseline_slice_end_for_stacktraces" => {
                                (&without, 2, baseline_met, 0x40, 3)
                            }
                            other => panic!("unexpected replay {other}"),
                        };
                        assert_eq!(variant.schedevents(), expected);
                        assert_eq!((len, position), (end + 1, end));
                        Ok((met, Some(timing_report_stack(thread, ip))))
                    },
                ),
            );
            match contradicted {
                Some(replay) => {
                    let error = result
                        .expect_err("the minimized target does not exempt final replay outcomes")
                        .to_string();
                    assert!(
                        error.contains(&format!("{replay} observed the opposite")),
                        "{error}"
                    );
                }
                None => {
                    let report = result
                        .unwrap()
                        .expect("a repeated pair produces a timing report");
                    assert_eq!(report.critical_event1.as_ref().unwrap().event_index, 3);
                    assert_eq!(report.critical_event2.as_ref().unwrap().event_index, 2);
                    assert!(same_frames(
                        report
                            .critical_event1
                            .as_ref()
                            .unwrap()
                            .stack
                            .as_ref()
                            .unwrap(),
                        &timing_report_stack(3, 0x30)
                    ));
                    assert!(same_frames(
                        report
                            .critical_event2
                            .as_ref()
                            .unwrap()
                            .stack
                            .as_ref()
                            .unwrap(),
                        &timing_report_stack(3, 0x40)
                    ));
                }
            }
        }
    }

    /// `--target-exit-code` compares the code `hermit run` exits with: the
    /// guest's own, or 128 plus the signal number. Before, it compared the
    /// raw wait status, so `--target-exit-code=121` never matched a run that
    /// exited 121 (raw 30976), and 134 matched SIGABRT only with a core dump.
    #[test]
    fn a_target_exit_code_is_the_one_hermit_run_exits_with() {
        use nix::sys::signal::Signal;
        let exact = |code: &str| code.parse::<ExitStatusConstraint>().unwrap();
        assert!(exact("121").is_match(ExitStatus::Exited(121)));
        assert!(!exact("121").is_match(ExitStatus::Exited(0)));
        assert!(exact("0").is_match(ExitStatus::Exited(0)));
        for coredump in [false, true] {
            let abort = ExitStatus::Signaled(Signal::SIGABRT, coredump);
            assert!(exact("134").is_match(abort), "core dump {coredump}");
            assert!(!exact("6").is_match(abort), "core dump {coredump}");
            assert!(exact("nonzero").is_match(abort));
        }
        assert!(exact("nonzero").is_match(ExitStatus::Exited(121)));
        assert!(!exact("nonzero").is_match(ExitStatus::Exited(0)));
        // A realtime signal, which nix's Signal cannot name: 128 + 40.
        assert!(exact("168").is_match(ExitStatus::SignaledRaw(40, false)));
        for out_of_range in ["256", "-1", "30976"] {
            assert!(
                out_of_range.parse::<ExitStatusConstraint>().is_err(),
                "{out_of_range} is not an exit code"
            );
        }
        // The line naming a missed exit code prints the code, not the raw
        // status (30976 for an exit of 121).
        let options =
            AnalyzeOpts::try_parse_from(["analyze", "--target-exit-code=3", "--", "/bin/true"])
                .unwrap();
        let missed = options.criteria_misses(&Output {
            status: ExitStatus::Exited(121),
            stdout: Vec::new(),
            stderr: Vec::new(),
        });
        assert_eq!(missed, ["  Exit code 121 is not what we're looking for."]);
    }

    /// A report written before the deciding event was reported still reads.
    #[test]
    fn a_report_without_a_deciding_event_reads() {
        let report: Report = serde_json::from_value(serde_json::json!({
            "header": "h",
            "additional_context": "c",
            "baseline_run": true,
            "critical_event1": {"event_index": 1, "stack": null},
            "critical_event2": {"event_index": 2, "stack": null},
        }))
        .unwrap();
        assert_eq!(report.deciding_event, None);
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("deciding_event")
        );
        // Nor had it a verdict: it named the critical events, and says so now.
        assert_eq!(report.verdict, Verdict::CriticalEvents);
        assert!(
            serde_json::to_string(&report)
                .unwrap()
                .starts_with(r#"{"verdict":"critical_events","#)
        );
    }

    /// A timing decision: the deciding thread runs on in both continuations,
    /// and the report names how long, and which thread runs next in each.
    #[test]
    fn a_timing_decision_names_the_thread_that_runs_next_in_each_continuation() {
        let with = events(&[5, 3, 3, 3, 7, 5]);
        let without = events(&[5, 3, 3, 5, 7]);
        let thread = DetTid::from_raw(3);
        let with = slice_from(&with, 1, thread);
        let without = slice_from(&without, 1, thread);
        assert_eq!(
            with,
            Slice {
                events: 3,
                branches: 30,
                next: Some((4, DetTid::from_raw(7)))
            }
        );
        assert_eq!(without.next, Some((3, DetTid::from_raw(5))));
        assert_eq!(slice_from(&events(&[3, 3]), 0, thread).next, None);

        let header = timing_decision_header(
            1,
            &SchedEvent::branches(thread, 10),
            (&with, &without),
            "matching stderr",
            NonZeroU64::new(200_000_000),
            None,
        );
        for expected in [
            "Replaying the first 1 events and then scheduling without chaos at a 200000000 ns timeslice does not meet the target criteria; replaying event #1 too",
            "it is a timing decision: with or without it, the scheduler runs thread 3 there",
            "thread 3 runs 3 events (30 retired conditional branches) from event #1 on, then thread 7 runs at event #4 (stack1), and the run meets the target criteria (matching stderr)",
            "Without it, scheduling without chaos at a 200000000 ns timeslice, thread 3 runs 2 events (20 retired conditional branches), then thread 5 runs at event #3 (stack2), and the run does not",
        ] {
            assert!(header.contains(expected), "no {expected:?} in\n{header}");
        }

        // The thread that runs next is where it was in both: stack1 and
        // stack2 show where thread 3 stops instead, and the next threads are
        // named without them.
        let header = timing_decision_header(
            1,
            &SchedEvent::branches(thread, 10),
            (&with, &without),
            "matching stderr",
            NonZeroU64::new(200_000_000),
            Some([3, 2]),
        );
        for expected in [
            "Replaying the first 1 events and then scheduling without chaos at a 200000000 ns timeslice does not meet the target criteria; replaying event #1 too",
            "from event #1 on, then thread 7 runs at event #4, and the run meets",
            "then thread 5 runs at event #3, and the run does not",
            "so stack1 and stack2 show where thread 3 is when its slice ends instead: at event #3 with the event, at event #2 without it.",
        ] {
            assert!(header.contains(expected), "no {expected:?} in\n{header}");
        }
        assert!(!header.contains("(stack1)"), "{header}");
    }

    /// The deciding thread's slice ends replace the next threads' stacks only
    /// when those have the same frames (whichever threads they are) and both
    /// were captured.
    #[test]
    fn slice_ends_are_reported_only_when_the_next_stacks_tell_nothing_apart() {
        let stack = |thread: i32, ips: &[u64]| -> PrettyBacktrace {
            let frames: Vec<_> = ips
                .iter()
                .map(|ip| {
                    serde_json::json!({
                        "frame": {"ip": ip, "is_signal": false},
                        "symbol": null,
                        "locations": []
                    })
                })
                .collect();
            serde_json::from_value(serde_json::json!({
                "thread_id": thread, "thread_name": null, "frames": frames
            }))
            .unwrap()
        };
        let thread = DetTid::from_raw(3);
        let with = slice_from(&events(&[5, 3, 3, 3, 7, 5]), 1, thread);
        let without = slice_from(&events(&[5, 3, 3, 5, 7]), 1, thread);
        let started = [0x10, 0x20];
        // Two different threads, both just started.
        let (seven, five) = (stack(7, &started), stack(5, &started));
        assert_eq!(
            slice_end_events(&with, &without, [Some(&seven), Some(&five)]),
            Some([3, 2])
        );
        let elsewhere = stack(5, &[0x30, 0x20]);
        assert_eq!(
            slice_end_events(&with, &without, [Some(&seven), Some(&elsewhere)]),
            None
        );
        assert_eq!(
            slice_end_events(&with, &without, [Some(&seven), None]),
            None
        );
        let alone = slice_from(&events(&[5, 3, 3]), 1, thread);
        assert_eq!(
            slice_end_events(&alone, &without, [Some(&seven), Some(&five)]),
            None
        );
    }

    #[test]
    fn a_same_thread_critical_pair_is_flagged_and_a_cross_thread_one_is_not() {
        let caveat = critical_pair_caveat(&critical(&[3, 3, 5], 1))
            .expect("two events of thread 3 cannot be reordered");
        assert!(caveat.contains("both belong to thread 3"), "{caveat}");

        assert_eq!(
            critical_pair_caveat(&critical(&[3, 3, 5], 2)),
            None,
            "3 then 5 is a race"
        );
    }

    /// The target's record replays as edited only when `--minimize` edited
    /// it: otherwise it is the target run's recording, whose replay stops
    /// where it diverges.
    #[test]
    fn the_target_record_replays_as_edited_only_after_minimization() {
        let workspace = tempfile::tempdir().unwrap();
        for (minimize, edited) in [(false, false), (true, true)] {
            let mut argv = vec!["analyze", "--", "/bin/true"];
            if minimize {
                argv.insert(1, "--minimize");
            }
            let mut options = AnalyzeOpts::try_parse_from(argv).unwrap();
            options.tmp_dir = Some(workspace.path().to_path_buf());
            let run =
                RunData::new_baseline(&options, "verify_target_endpoint".to_string()).unwrap();
            let run =
                options.replaying_the_target_record(run, workspace.path().join("target.preempts"));
            assert_eq!(
                run.into_runopts()
                    .det_opts
                    .det_config
                    .replay_edited_preemptions,
                edited,
                "--minimize: {minimize}"
            );
        }
    }

    /// `analyze` and `bisect` take the small `--max-timeslice` notice from the
    /// run arguments every trial shares, where the host can arm the timer the
    /// trials need, and give none for the default.
    #[test]
    fn trials_get_the_small_max_timeslice_notice_from_their_run_arguments() {
        let parse = |run: &[&str]| {
            let mut argv = vec!["analyze", "--"];
            argv.extend(run);
            AnalyzeOpts::try_parse_from(argv).unwrap()
        };
        let timer = crate::app::run::reverie_timer_support_for_tests();
        let small = parse(&["--max-timeslice=1000", "/bin/true"]);
        // A margin of the test's own, not the process's PMU configuration,
        // which `--skid-margin` tests in this binary must install first.
        let margin: fn() -> u64 = || 10_000;
        let notice = small.small_trial_max_timeslice_notice(margin);
        assert_eq!(notice.is_some(), timer, "{notice:?}");
        if let Some(notice) = notice {
            assert!(
                notice.starts_with("NOTICE: --max-timeslice=1000 "),
                "{notice}"
            );
        }
        assert_eq!(
            parse(&["/bin/true"]).small_trial_max_timeslice_notice(margin),
            None
        );
    }

    /// A trial that deadlocked under Hermit's model is neither on nor off
    /// target, under the default nonzero target or any other: it fails with
    /// the deadlock's outcome, while the same output from a guest that exited
    /// 121 itself is judged as usual.
    #[test]
    fn a_deadlocked_trial_is_neither_on_nor_off_target() {
        let output = Output {
            status: ExitStatus::Exited(detcore_model::HERMIT_GUEST_DEADLOCK_EXIT),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        for target in [None, Some("--target-exit-code=any")] {
            let mut argv = vec!["analyze", "--analyze-seed=7"];
            argv.extend(target);
            argv.extend(["--", "/bin/true"]);
            let options = AnalyzeOpts::try_parse_from(argv).unwrap();
            let error = options
                .trial_matches(&output, Some(detcore::TerminalOutcome::GuestDeadlock))
                .unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<crate::app::container::SchedulerOutcome>(),
                    Some(crate::app::container::SchedulerOutcome(
                        detcore::TerminalOutcome::GuestDeadlock,
                        _
                    ))
                ),
                "{target:?}: {error:#}"
            );
            assert!(
                options.trial_matches(&output, None).unwrap(),
                "{target:?}: a guest's own 121 is judged as usual"
            );
        }
    }

    /// A trial that `--virtual-timeout` stopped is neither on nor off target
    /// either, under the default nonzero target or any other: it fails with
    /// the bound's outcome, while the same output from a guest that exited 124
    /// itself is judged as usual.
    #[test]
    fn a_virtual_timeout_trial_is_neither_on_nor_off_target() {
        let outcome = detcore::TerminalOutcome::VirtualTimeout { bound_ns: 9 };
        let output = Output {
            status: ExitStatus::Exited(outcome.exit_status()),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        for target in [None, Some("--target-exit-code=any")] {
            let mut argv = vec!["analyze", "--analyze-seed=7"];
            argv.extend(target);
            argv.extend(["--", "/bin/true"]);
            let options = AnalyzeOpts::try_parse_from(argv).unwrap();
            let error = options.trial_matches(&output, Some(outcome)).unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<crate::app::container::SchedulerOutcome>(),
                    Some(crate::app::container::SchedulerOutcome(o, _)) if *o == outcome
                ),
                "{target:?}: {error:#}"
            );
            assert!(
                options.trial_matches(&output, None).unwrap(),
                "{target:?}: a guest's own 124 is judged as usual"
            );
        }
    }

    /// A search round whose trial `--max-log-bytes` ended stops the `--search`
    /// loop and returns that error, still a `LogCapExceeded`, so main reports
    /// it as the cap (123). Before, the loop panicked on any round's error.
    #[test]
    fn a_failing_search_round_ends_the_search_with_its_error() {
        let options =
            AnalyzeOpts::try_parse_from(["analyze", "--analyze-seed=7", "--", "/bin/true"])
                .unwrap();
        for failing_round in 1..=4 {
            let mut rounds = 0;
            let result = options.search_rounds(|round, _sched_seed| {
                assert_eq!(round, rounds, "rounds are numbered from 0");
                rounds += 1;
                if rounds == failing_round {
                    return Err(Error::new(LogCapExceeded));
                }
                // An earlier round finished and did not match.
                Ok(None)
            });
            let Err(error) = result else {
                panic!("round {failing_round} failed, yet the search returned a run")
            };
            assert!(
                error.downcast_ref::<LogCapExceeded>().is_some(),
                "round {failing_round}: the error lost its type: {error:#}"
            );
            assert_eq!(
                rounds, failing_round,
                "the search ran more rounds after round {failing_round} failed"
            );
        }
    }

    const RECORDED: &str = "2000-12-31T23:59:59.123456789Z";
    const RECORDED_RFC3339: &str = "2000-12-31T23:59:59.123456789+00:00";
    const OTHER: &str = "2026-01-01T00:00:00Z";

    /// A synthetic preemption record of three branch events of thread 3 that
    /// states the qualified RCB metric explicitly. It records no run; a
    /// checked-in recording's producer is unknown, so none is relabelled.
    fn synthetic_record() -> serde_json::Value {
        let tid = detcore::DetTid::from_raw(3);
        let mut writer = detcore::preemptions::PreemptionWriter::new(None).with_identity(
            detcore::preemptions::HistoryIdentity::Known(
                reverie::pmu_config::RcbMetric::ConditionalBranchesRetiredUserV1,
            ),
        );
        writer.register_thread(tid, detcore::DEFAULT_PRIORITY);
        for count in [1, 2, 3] {
            writer.insert_schedevent(SchedEvent::branches(tid, count));
        }
        serde_json::from_str(&writer.into_string()).unwrap()
    }

    /// The settings of a record from `synthetic_record`, inside its identity
    /// envelope.
    fn settings(record: &mut serde_json::Value) -> &mut serde_json::Value {
        &mut record["rcb_history"]["recording"]
    }

    /// A preemption record written to `dir` under `name`, with the given
    /// recorded epoch.
    fn record_with_epoch(dir: &Path, name: &str, epoch: Option<&str>) -> PathBuf {
        let mut record = synthetic_record();
        if let Some(epoch) = epoch {
            settings(&mut record)["epoch"] = serde_json::Value::from(epoch);
        }
        let path = dir.join(format!("{name}.json"));
        std::fs::write(&path, record.to_string()).unwrap();
        path
    }

    /// Through `prepare`, which `main` runs before phase 0: the trial
    /// configuration `hermit analyze` would use for these records, or its
    /// refusal.
    fn prepared_analysis(
        dir: &Path,
        run1: Option<&str>,
        run2: Option<&str>,
        run_args: &[&str],
    ) -> anyhow::Result<AnalyzeOpts> {
        let run1 = format!(
            "--run1-preemptions={}",
            record_with_epoch(dir, "run1", run1).display()
        );
        let run2 = run2.map(|epoch| {
            format!(
                "--run2-preemptions={}",
                record_with_epoch(dir, "run2", Some(epoch)).display()
            )
        });
        let mut argv = vec!["hermit", "analyze", run1.as_str()];
        argv.extend(run2.as_deref());
        argv.push("--");
        argv.extend(run_args);
        argv.push(crate::trial_test_program());
        let args = crate::app::Args::try_parse_from(&argv).unwrap();
        let crate::app::Subcommand::Analyze(mut options) = args.command else {
            panic!("{argv:?} is not analyze")
        };
        options.prepare(&args.global)?;
        options.tmp_dir = Some(dir.to_path_buf());
        Ok(*options)
    }

    /// Analyze runs every trial, the baseline it records without `--chaos`
    /// included, under the `--expired-wait-charge` of its target: the run
    /// arguments' own, or else `--run1-preemptions`'s rule, or else `each`
    /// for the chaos target it records itself. The value is put in the run
    /// arguments, every record analyze writes carries it, and a
    /// `--run2-preemptions` record under the other rule is refused.
    #[test]
    fn analyze_runs_every_trial_under_the_targets_expired_wait_charge() {
        use detcore_model::config::ExpiredWaitCharge;
        let dir = tempfile::tempdir().unwrap();
        let record = |name: &str, once: bool| {
            let path = record_with_epoch(dir.path(), name, None);
            let mut value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            if once {
                settings(&mut value)["expired_wait_runs_charged_once"] =
                    serde_json::Value::from(true);
            }
            std::fs::write(&path, value.to_string()).unwrap();
            path
        };
        let prepare = |run1: Option<&Path>, run2: Option<&Path>, run_args: &[&str]| {
            let run1 = run1.map(|path| format!("--run1-preemptions={}", path.display()));
            let run2 = run2.map(|path| format!("--run2-preemptions={}", path.display()));
            let mut argv = vec!["hermit", "analyze"];
            argv.extend(run1.as_deref());
            argv.extend(run2.as_deref());
            argv.push("--");
            argv.extend(run_args);
            argv.push(crate::trial_test_program());
            let args = super::super::super::Args::try_parse_from(&argv).unwrap();
            let super::super::super::Subcommand::Analyze(mut options) = args.command else {
                panic!("{argv:?} is not analyze")
            };
            options.prepare(&args.global).map(|_| options)
        };
        let each = record("each", false);
        let once = record("once", true);
        let written = |options: &AnalyzeOpts| {
            let (failing, passing, trial) = (
                dir.path().join("final-failing.json"),
                dir.path().join("final-passing.json"),
                dir.path().join("trial.json"),
            );
            options.write_final_schedules(Vec::new(), &failing, Vec::new(), &passing, &[]);
            options
                .write_trial_schedule_from(Vec::new(), &[], &trial)
                .unwrap();
            [failing, passing, trial].map(|path| {
                detcore::preemptions::read_recorded_expired_wait_runs_charged_once(&path).unwrap()
            })
        };
        for (run1, run2, run_args, expected) in [
            (None, None, vec![], ExpiredWaitCharge::Each),
            (
                None,
                None,
                vec!["--expired-wait-charge=once"],
                ExpiredWaitCharge::Once,
            ),
            (Some(&each), None, vec![], ExpiredWaitCharge::Each),
            (Some(&once), None, vec![], ExpiredWaitCharge::Once),
            (Some(&once), Some(&once), vec![], ExpiredWaitCharge::Once),
            (Some(&each), Some(&each), vec![], ExpiredWaitCharge::Each),
        ] {
            let case = format!("{run1:?} {run2:?} {run_args:?}");
            let options = prepare(
                run1.map(|p| p.as_path()),
                run2.map(|p| p.as_path()),
                &run_args,
            )
            .unwrap_or_else(|error| panic!("{case}: {error:#}"));
            assert_eq!(options.trial_expired_wait_charge(), expected, "{case}");
            assert_eq!(
                written(&options),
                [expected == ExpiredWaitCharge::Once; 3],
                "{case}"
            );
        }
        // Without --run1-preemptions the trials use `each`, so a plain
        // (`once`) --run2-preemptions baseline is refused.
        assert_eq!(
            prepare(None, Some(&each), &[])
                .unwrap()
                .trial_expired_wait_charge(),
            ExpiredWaitCharge::Each
        );
        assert!(prepare(None, Some(&once), &[]).is_err());
        for (run1, run2, run_args) in [
            (&once, Some(&each), vec![]),
            (&each, Some(&once), vec![]),
            (&once, None, vec!["--expired-wait-charge=each"]),
        ] {
            let case = format!("{run1:?} {run2:?} {run_args:?}");
            let error = prepare(Some(run1), run2.map(|p| p.as_path()), &run_args).expect_err(&case);
            assert!(
                format!("{error:#}").contains("--expired-wait-charge"),
                "{case}: {error:#}"
            );
        }
    }

    /// Analyze runs every trial, the baseline it records without `--chaos`
    /// included, under the `--sleep-registration` of its target: the run
    /// arguments' own, or else `--run1-preemptions`'s rule, or else
    /// `when-chosen` for the chaos target it records itself. The value is put
    /// in the run arguments, every record analyze writes carries it, and a
    /// `--run2-preemptions` record under the other rule is refused.
    #[test]
    fn analyze_runs_every_trial_under_the_targets_sleep_registration() {
        use detcore_model::config::SleepRegistration;
        let dir = tempfile::tempdir().unwrap();
        let record = |name: &str, first_pass: bool| {
            let path = record_with_epoch(dir.path(), name, None);
            let mut value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            if first_pass {
                settings(&mut value)["queued_sleeps_registered_at_first_pass"] =
                    serde_json::Value::from(true);
            }
            std::fs::write(&path, value.to_string()).unwrap();
            path
        };
        let prepare = |run1: Option<&Path>, run2: Option<&Path>, run_args: &[&str]| {
            let run1 = run1.map(|path| format!("--run1-preemptions={}", path.display()));
            let run2 = run2.map(|path| format!("--run2-preemptions={}", path.display()));
            let mut argv = vec!["hermit", "analyze"];
            argv.extend(run1.as_deref());
            argv.extend(run2.as_deref());
            argv.push("--");
            argv.extend(run_args);
            argv.push(crate::trial_test_program());
            let args = crate::app::Args::try_parse_from(&argv).unwrap();
            let crate::app::Subcommand::Analyze(mut options) = args.command else {
                panic!("{argv:?} is not analyze")
            };
            options.prepare(&args.global).map(|_| options)
        };
        let chosen = record("when-chosen", false);
        let first = record("first-pass", true);
        let written = |options: &AnalyzeOpts| {
            let (failing, passing, trial) = (
                dir.path().join("final-failing.json"),
                dir.path().join("final-passing.json"),
                dir.path().join("trial.json"),
            );
            options.write_final_schedules(Vec::new(), &failing, Vec::new(), &passing, &[]);
            options
                .write_trial_schedule_from(Vec::new(), &[], &trial)
                .unwrap();
            [failing, passing, trial].map(|path| {
                detcore::preemptions::read_recorded_queued_sleeps_registered_at_first_pass(&path)
                    .unwrap()
            })
        };
        for (run1, run2, run_args, expected) in [
            (None, None, vec![], SleepRegistration::WhenChosen),
            (
                None,
                None,
                vec!["--sleep-registration=first-pass"],
                SleepRegistration::FirstPass,
            ),
            (Some(&chosen), None, vec![], SleepRegistration::WhenChosen),
            (Some(&first), None, vec![], SleepRegistration::FirstPass),
            (
                Some(&first),
                Some(&first),
                vec![],
                SleepRegistration::FirstPass,
            ),
            (
                Some(&chosen),
                Some(&chosen),
                vec![],
                SleepRegistration::WhenChosen,
            ),
        ] {
            let case = format!("{run1:?} {run2:?} {run_args:?}");
            let options = prepare(
                run1.map(|p| p.as_path()),
                run2.map(|p| p.as_path()),
                &run_args,
            )
            .unwrap_or_else(|error| panic!("{case}: {error:#}"));
            assert_eq!(options.trial_sleep_registration(), expected, "{case}");
            assert_eq!(
                written(&options),
                [expected == SleepRegistration::FirstPass; 3],
                "{case}"
            );
        }
        // Without --run1-preemptions the trials use `when-chosen`, so a plain
        // (first-pass) --run2-preemptions baseline is refused.
        assert_eq!(
            prepare(None, Some(&chosen), &[])
                .unwrap()
                .trial_sleep_registration(),
            SleepRegistration::WhenChosen
        );
        assert!(prepare(None, Some(&first), &[]).is_err());
        for (run1, run2, run_args) in [
            (&first, Some(&chosen), vec![]),
            (&chosen, Some(&first), vec![]),
            (&first, None, vec!["--sleep-registration=when-chosen"]),
        ] {
            let case = format!("{run1:?} {run2:?} {run_args:?}");
            let error = prepare(Some(run1), run2.map(|p| p.as_path()), &run_args).expect_err(&case);
            assert!(
                format!("{error:#}").contains("--sleep-registration"),
                "{case}: {error:#}"
            );
        }
    }

    /// Analyze refuses, before any trial, a `--run1-preemptions` record made
    /// under another `--pipe-wake-latency` than the trials' own, and any
    /// record in its run arguments; its final schedules carry the trials'
    /// value (https://github.com/rrnewton/hermit/issues/4380).
    #[test]
    fn analyze_refuses_records_under_another_pipe_wake_latency() {
        let dir = tempfile::tempdir().unwrap();
        let record = |name: &str, latency: Option<u64>| {
            let path = record_with_epoch(dir.path(), name, None);
            let mut value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            if let Some(latency) = latency {
                settings(&mut value)["pipe_wake_latency"] = serde_json::Value::from(latency);
            }
            std::fs::write(&path, value.to_string()).unwrap();
            path
        };
        let prepare = |run1: &Path, run_args: &[&str]| {
            let run1 = format!("--run1-preemptions={}", run1.display());
            let mut argv = vec!["hermit", "analyze", run1.as_str(), "--"];
            argv.extend(run_args);
            argv.push(crate::trial_test_program());
            let args = crate::app::Args::try_parse_from(&argv).unwrap();
            let crate::app::Subcommand::Analyze(mut options) = args.command else {
                panic!("{argv:?} is not analyze")
            };
            options.prepare(&args.global).map(|_| options)
        };
        let off = record("off", None);
        let zero = record("zero", Some(0));
        let options = prepare(&zero, &["--pipe-wake-latency=0"]).unwrap();
        assert_eq!(options.trial_pipe_wake_latency(), Some(0));
        // Every record analyze writes carries the trials' latency: the final
        // schedules, each trial's schedule, and minimize's records.
        let written = |options: &AnalyzeOpts| {
            let (failing, passing, trial) = (
                dir.path().join("final-failing.json"),
                dir.path().join("final-passing.json"),
                dir.path().join("trial.json"),
            );
            options.write_final_schedules(Vec::new(), &failing, Vec::new(), &passing, &[]);
            options
                .write_trial_schedule_from(Vec::new(), &[], &trial)
                .unwrap();
            [failing, passing, trial]
                .map(|path| detcore::preemptions::read_recorded_pipe_wake_latency(&path).unwrap())
        };
        assert_eq!(written(&options), [Some(0); 3]);
        assert_eq!(
            options
                .stamp_trial_record(PreemptionRecord::from_vecs_with_identity(
                    &Default::default(),
                    None
                ))
                .pipe_wake_latency(),
            Some(0)
        );
        let options_off = prepare(&off, &[]).unwrap();
        assert_eq!(written(&options_off), [None; 3]);
        let replay_flag = format!("--replay-preemptions-from={}", zero.display());
        for (run1, run_args, named) in [
            (&zero, vec![], "--run1-preemptions"),
            (&off, vec!["--pipe-wake-latency=0"], "--run1-preemptions"),
        ] {
            let error = prepare(run1, &run_args).unwrap_err();
            assert!(
                error
                    .downcast_ref::<crate::app::container::PolicyRefusal>()
                    .is_some(),
                "{error:#}"
            );
            let message = format!("{error:#}");
            assert!(
                message.contains(named) && message.contains("cannot reproduce the run"),
                "{run_args:?}: {message}"
            );
        }
        // A record in the run arguments is refused before any recording is
        // read, whatever its latency (`RunOpts::options_trials_refuse`).
        let error = prepare(&off, &[replay_flag.as_str()]).unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::app::container::PolicyRefusal>()
                .is_some(),
            "{error:#}"
        );
        assert!(
            format!("{error:#}").contains("refuse --replay-preemptions-from in the run arguments"),
            "{error:#}"
        );
    }

    /// `--chaos-instruction-offset` in analyze and bisect: their trials replay
    /// the offsets the schedule traces carry, so a record with offsets, or
    /// run arguments that draw them, are analyzed rather than refused. Each
    /// trial that replays a record, and the baseline without chaos, draws no
    /// offsets of its own; the search's chaos runs keep the option. Every
    /// schedule analyze writes (each trial's, the final ones) keeps its
    /// events' offsets, stamped with the offsets format
    /// (`INSTRUCTION_OFFSET_FORMAT`). Recordings with and without offsets
    /// combine. Refused before any trial: a record whose rows hold offsets its
    /// schedule trace does not, a record of a newer format, and offsets the
    /// trials cannot stop at (imprecise timers, `--imprecise-search`).
    #[test]
    fn analyze_carries_instruction_offsets_through_its_trials() {
        use detcore::preemptions::InstructionOffset;
        use detcore::preemptions::PreemptionWriter;
        use detcore::types::DetTid;
        let dir = tempfile::tempdir().unwrap();
        let tid = DetTid::from_raw(3);
        let offset = InstructionOffset {
            rcb_target: 18,
            instructions: 4,
        };
        let batch = |offset: Option<InstructionOffset>| {
            SchedEvent::branches(tid, 22).with_instruction_offset(offset)
        };
        let record = |name: &str, offset: Option<InstructionOffset>| {
            let mut writer = PreemptionWriter::new(None).with_identity(
                detcore::preemptions::HistoryIdentity::Known(
                    reverie::pmu_config::RcbMetric::ConditionalBranchesRetiredUserV1,
                ),
            );
            writer.register_thread(tid, detcore::DEFAULT_PRIORITY);
            writer.insert_reprioritization(
                tid,
                detcore::types::LogicalTime::from_nanos(220),
                22,
                detcore::DEFAULT_PRIORITY,
                5,
                offset,
            );
            writer.insert_schedevent(batch(offset));
            let path = dir.path().join(format!("{name}.json"));
            std::fs::write(&path, writer.into_string()).unwrap();
            path
        };
        let edited = |name: &str, edit: &dyn Fn(&mut serde_json::Value)| {
            let path = record(name, Some(offset));
            let mut json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            // The fixture states its identity in the envelope; edits name
            // fields of the record it carries.
            edit(&mut json["rcb_history"]["recording"]);
            std::fs::write(&path, json.to_string()).unwrap();
            path
        };
        let prepare = |run1: &Path, run2: Option<&Path>, flags: &[&str], run_args: &[&str]| {
            let run1 = format!("--run1-preemptions={}", run1.display());
            let run2 = run2.map(|path| format!("--run2-preemptions={}", path.display()));
            let mut argv = vec!["hermit", "analyze", run1.as_str()];
            argv.extend(run2.as_deref());
            argv.extend(flags);
            argv.push("--");
            argv.extend(run_args);
            argv.push(crate::trial_test_program());
            let args = crate::app::Args::try_parse_from(&argv).unwrap();
            let crate::app::Subcommand::Analyze(mut options) = args.command else {
                panic!("{argv:?} is not analyze")
            };
            options.prepare(&args.global).map(|_| options)
        };
        let with = record("with", Some(offset));
        let without = record("without", None);

        // Accepted: a record with offsets, alone or beside one without, and
        // run arguments that draw offsets. Each such analysis replays offsets;
        // one without any does not.
        let options = prepare(&with, None, &[], &[]).unwrap();
        assert!(options.replays_instruction_offsets);
        assert!(
            prepare(&with, Some(&without), &[], &[])
                .unwrap()
                .replays_instruction_offsets
        );
        assert!(
            prepare(&without, Some(&with), &[], &[])
                .unwrap()
                .replays_instruction_offsets
        );
        let drawing = prepare(
            &without,
            None,
            &[],
            &["--chaos", "--chaos-instruction-offset=8"],
        )
        .unwrap();
        assert!(drawing.replays_instruction_offsets);
        let plain = prepare(&without, None, &[], &["--chaos"]).unwrap();
        assert!(!plain.replays_instruction_offsets);

        // Its schedule replays run without chaos (main's logical-replay
        // trials, f98d92f70a4), whose draws have no offset.
        let chaotic = prepare(&with, None, &[], &["--chaos"]).unwrap();
        for (mut analysis, chaos) in [(chaotic, false), (plain.clone(), false)] {
            analysis.tmp_dir = Some(dir.path().to_path_buf());
            let raw = RunData::raw_runopts(&analysis);
            assert!(raw.det_opts.det_config.chaos);
            let replay = RunData::new(&analysis, "schedule-trial".to_owned(), raw)
                .with_schedule_replay_from(with.clone())
                .into_runopts();
            assert_eq!(replay.det_opts.det_config.chaos, chaos);
            assert_eq!(replay.det_opts.det_config.chaos_instruction_offset, 0);
        }

        // The search's chaos run keeps the option; a replay and a run without
        // chaos draw none.
        let raw = RunData::raw_runopts(&drawing);
        assert_eq!(raw.det_opts.det_config.chaos_instruction_offset, 8);
        for replay in ["preemptions", "schedule", "baseline"] {
            let mut trial = raw.clone();
            let config = &mut trial.det_opts.det_config;
            match replay {
                "preemptions" => config.replay_preemptions_from = Some(with.clone()),
                "schedule" => config.replay_schedule_from = Some(with.clone()),
                _ => config.chaos = false,
            }
            RunData::draw_no_instruction_offsets(&mut trial);
            assert_eq!(
                trial.det_opts.det_config.chaos_instruction_offset, 0,
                "{replay}"
            );
        }
        let mut search = raw;
        RunData::draw_no_instruction_offsets(&mut search);
        assert_eq!(search.det_opts.det_config.chaos_instruction_offset, 8);

        // Every schedule analyze writes keeps its events' offsets.
        let (failing, passing, trial) = (
            dir.path().join("final-failing.json"),
            dir.path().join("final-passing.json"),
            dir.path().join("trial.json"),
        );
        options.write_final_schedules(
            vec![batch(Some(offset))],
            &failing,
            vec![batch(None)],
            &passing,
            &[],
        );
        options
            .write_trial_schedule_from(vec![batch(None), batch(Some(offset))], &[], &trial)
            .unwrap();
        // A schedule without offsets keeps the sources' timing format, below
        // the offsets format.
        let offsets_format = u64::from(detcore::preemptions::INSTRUCTION_OFFSET_FORMAT);
        for (path, expected, carries) in [
            (&failing, offsets_format, true),
            (
                &passing,
                u64::from(detcore::preemptions::BACKGROUND_STARTS_FORMAT - 1),
                false,
            ),
            (&trial, offsets_format, true),
        ] {
            let json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(json["format_version"].as_u64(), Some(expected), "{json}");
            let written = PreemptionReader::new(path).load_all();
            assert_eq!(
                written.schedule_carries_instruction_offsets(),
                carries,
                "{json}"
            );
        }

        // Refused before any trial.
        // Rows with offsets in format 6, a schedule trace without them: as a
        // Hermit whose schedule traces did not hold offsets wrote it.
        let rows_only = edited("rows-only", &|json| {
            let object = json.as_object_mut().unwrap();
            object["format_version"] =
                serde_json::json!(detcore::preemptions::INSTRUCTION_OFFSET_ROWS_FORMAT);
            object["global"][0]
                .as_object_mut()
                .unwrap()
                .remove("instruction_offset");
        });
        // A format this Hermit does not read is refused before anything else
        // is read from the record: here its epoch, which the run arguments'
        // --epoch would contradict.
        let newer = edited("newer", &|json| {
            json["format_version"] =
                (detcore::preemptions::PREEMPTION_RECORD_FORMAT_MAX + 1).into();
            json["epoch"] = "2001-02-03T04:05:06Z".into();
        });
        // Recorded under --chaos-per-thread-slowdown: its rows hold slowdown
        // epochs, which a schedule replay without chaos does not apply.
        let slowed = edited("slowed", &|json| {
            json["per_thread"]["3"]["chaos_epochs"] =
                serde_json::json!([{"logical_time": 0, "epoch": 0, "factor": 4294967296_u64}]);
        });
        let imprecise_search: &[&str] = &["--imprecise-search"];
        let epoch: &[&str] = &["--epoch=2026-01-01T00:00:00Z"];
        // Main's `validate_format` message names the newer format.
        let newer_refusal = format!(
            "record format Some({}) with 0 time skips",
            detcore::preemptions::PREEMPTION_RECORD_FORMAT_MAX + 1
        );
        for (run1, run2, flags, run_args, expected) in [
            (
                &rows_only,
                None,
                &[][..],
                &[][..],
                "its schedule trace does not record the instruction offsets its rows hold",
            ),
            (&without, Some(&rows_only), &[], &[], "--run2-preemptions"),
            (&newer, None, &[], epoch, newer_refusal.as_str()),
            (&without, Some(&newer), &[], epoch, newer_refusal.as_str()),
            (&slowed, None, &[], &[], "recorded with it"),
            (
                &with,
                None,
                &[],
                &["--chaos", "--chaos-per-thread-slowdown"],
                "the run arguments' --chaos-per-thread-slowdown",
            ),
            (
                &with,
                None,
                &[],
                &["--imprecise-timers"],
                "--imprecise-timers takes no single steps",
            ),
            (
                &without,
                None,
                imprecise_search,
                &["--chaos", "--chaos-instruction-offset=8"],
                "--imprecise-search searches with imprecise timers",
            ),
        ] {
            let error = prepare(run1, run2.map(PathBuf::as_path), flags, run_args).unwrap_err();
            assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
            assert!(
                format!("{error:#}").contains(expected),
                "{expected}: {error:#}"
            );
        }
        // Schedule offsets in a record of no format: malformed, an error
        // rather than a policy refusal.
        let malformed = edited("malformed", &|json| {
            json.as_object_mut().unwrap().remove("format_version");
        });
        let error = prepare(&malformed, None, &[], &[]).unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_none(), "{error:#}");
        assert!(format!("{error:#}").contains("malformed"), "{error:#}");
        // The slowdown refusal names the change that lifts it.
        let error = prepare(&slowed, None, &[], &[]).unwrap_err();
        assert!(format!("{error:#}").contains("#4614"), "{error:#}");
        // An analysis without offsets keeps its slowdown, as before.
        prepare(
            &without,
            None,
            &[],
            &["--chaos", "--chaos-per-thread-slowdown"],
        )
        .unwrap();
    }

    /// Every record analyze writes states the trials' signal-state copy
    /// setting, and a recording made under the other setting is refused
    /// before any trial; one that states no setting is accepted.
    #[test]
    fn analyze_stamps_and_checks_the_signal_state_copy_setting() {
        let dir = tempfile::tempdir().unwrap();
        let record = |name: &str, copy: Option<bool>| {
            let path = record_with_epoch(dir.path(), name, None);
            let mut value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            if let Some(copy) = copy {
                settings(&mut value)["signal_state_copy"] = serde_json::Value::from(copy);
            }
            std::fs::write(&path, value.to_string()).unwrap();
            path
        };
        let prepare = |run1: &Path, run_args: &[&str]| {
            let run1 = format!("--run1-preemptions={}", run1.display());
            let mut argv = vec!["hermit", "analyze", run1.as_str(), "--"];
            argv.extend(run_args);
            argv.push(crate::trial_test_program());
            let args = crate::app::Args::try_parse_from(&argv).unwrap();
            let crate::app::Subcommand::Analyze(mut options) = args.command else {
                panic!("{argv:?} is not analyze")
            };
            options.prepare(&args.global).map(|_| options)
        };
        let unsaid = record("unsaid", None);
        let on = record("on", Some(true));
        let off = record("off", Some(false));
        let written = |options: &AnalyzeOpts| {
            let trial = dir.path().join("copy-trial.json");
            options
                .write_trial_schedule_from(Vec::new(), &[], &trial)
                .unwrap();
            detcore::preemptions::read_recorded_signal_state_copy(&trial).unwrap()
        };
        let default = prepare(&on, &[]).unwrap();
        assert!(default.trial_signal_state_copy());
        assert_eq!(written(&default), Some(true));
        let copy_off = prepare(&off, &["--no-signal-state-copy"]).unwrap();
        assert_eq!(written(&copy_off), Some(false));
        assert!(prepare(&unsaid, &[]).is_ok());
        assert!(prepare(&unsaid, &["--no-signal-state-copy"]).is_ok());
        for (run1, run_args) in [(&off, vec![]), (&on, vec!["--no-signal-state-copy"])] {
            let error = prepare(run1, &run_args).unwrap_err();
            assert!(
                error
                    .downcast_ref::<crate::app::container::PolicyRefusal>()
                    .is_some(),
                "{error:#}"
            );
            assert!(
                format!("{error:#}").contains("signal-state copy"),
                "{error:#}"
            );
        }
    }

    /// Runs `test` (this module's test of that name) in two child processes,
    /// once with `HERMIT_EPOCH` unset and once set to [`OTHER`], and returns
    /// `None`. Inside such a child it returns the arm, `"unset"` or `"set"`.
    /// `HERMIT_EPOCH` counts as an explicit epoch, so the validation's
    /// forwarded value cannot decide the checks.
    fn epoch_environment_arm(test: &str) -> Option<String> {
        const CHILD: &str = "HERMIT_ANALYZE_EPOCH_TEST_CHILD";
        if let Some(arm) = std::env::var_os(CHILD) {
            return Some(arm.into_string().unwrap());
        }
        let name = format!("{}::{test}", module_path!().split_once("::").unwrap().1);
        for arm in ["unset", "set"] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", &name, "--nocapture"])
                .env(CHILD, arm);
            if arm == "set" {
                child.env("HERMIT_EPOCH", OTHER);
            } else {
                child.env_remove("HERMIT_EPOCH");
            }
            let output = child.output().unwrap();
            assert!(output.status.success(), "{arm}: {output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{arm}: the child ran no test: {output:?}"
            );
        }
        None
    }

    fn refused(error: anyhow::Error, expected: &str) {
        assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
        assert!(error.to_string().contains(expected), "{error:#}");
    }

    /// The trial that replays `--run1-preemptions` starts from the epoch the
    /// record was made under, as `hermit run` replaying it does
    /// (https://github.com/rrnewton/hermit/issues/3870). Before, it started
    /// from the run arguments' epoch, the default when none was given. The
    /// checks run in a child process whose environment fixes `HERMIT_EPOCH`,
    /// which counts as an explicit epoch: once unset, and once set to an epoch
    /// other than the recorded one.
    #[test]
    fn analyze_replays_a_record_from_the_epoch_it_was_recorded_under() {
        let Some(arm) =
            epoch_environment_arm("analyze_replays_a_record_from_the_epoch_it_was_recorded_under")
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        if arm == "set" {
            refused(
                prepared_analysis(dir, Some(RECORDED), None, &[]).unwrap_err(),
                &format!(
                    "the explicit virtual-time epoch 2026-01-01T00:00:00+00:00 (from --epoch or \
                     HERMIT_EPOCH) differs from the epoch {RECORDED_RFC3339} that \
                     --run1-preemptions"
                ),
            );
            return;
        }

        // A record without an epoch keeps the default.
        let analysis = prepared_analysis(dir, None, None, &[]).unwrap();
        // No `--epoch` is added; `--expired-wait-charge` and
        // `--sleep-registration` always are.
        assert_eq!(
            analysis.run_arg,
            [
                "--expired-wait-charge=each",
                "--sleep-registration=when-chosen"
            ]
        );
        assert_eq!(analysis.trial_epoch_for_test(), "2026-01-01T00:00:00+00:00");

        // The recorded epoch reaches the trials, from either record.
        let analysis = prepared_analysis(dir, Some(RECORDED), None, &[]).unwrap();
        assert_eq!(analysis.trial_epoch_for_test(), RECORDED_RFC3339);
        let analysis = prepared_analysis(dir, None, Some(RECORDED), &[]).unwrap();
        assert_eq!(analysis.trial_epoch_for_test(), RECORDED_RFC3339);

        // An explicit epoch equal to the recorded one adds no second --epoch.
        let analysis =
            prepared_analysis(dir, Some(RECORDED), None, &["--epoch", RECORDED]).unwrap();
        // No `--epoch` is added; `--expired-wait-charge` and
        // `--sleep-registration` always are.
        assert_eq!(
            analysis.run_arg,
            [
                "--expired-wait-charge=each",
                "--sleep-registration=when-chosen"
            ]
        );
        assert_eq!(analysis.trial_epoch_for_test(), RECORDED_RFC3339);

        // A different explicit epoch is refused, naming the remedy.
        refused(
            prepared_analysis(dir, Some(RECORDED), None, &["--epoch", OTHER]).unwrap_err(),
            &format!("pass --epoch={RECORDED_RFC3339}"),
        );

        // Two records under different epochs are refused, naming both.
        refused(
            prepared_analysis(dir, Some(RECORDED), Some(OTHER), &[]).unwrap_err(),
            &format!(
                "was recorded under the virtual-time epoch {RECORDED_RFC3339} and \
                 --run2-preemptions"
            ),
        );
    }

    /// A network trace the run arguments replay (`--replay-networking`)
    /// releases its inputs at absolute virtual times measured from its own
    /// epoch, and every trial replays it. The trials start from that epoch,
    /// and a trace that disagrees with a preemption record or an explicit
    /// epoch is refused before any trial, as `hermit run` refuses it
    /// (https://github.com/rrnewton/hermit/issues/3875). Before, the trials
    /// replayed it from the run arguments' epoch.
    #[test]
    fn analyze_replays_a_network_trace_from_the_epoch_it_was_recorded_under() {
        let Some(arm) = epoch_environment_arm(
            "analyze_replays_a_network_trace_from_the_epoch_it_was_recorded_under",
        ) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let trace = |name: &str, epoch: &str| {
            let path = dir.join(format!("{name}.trace"));
            detcore_model::network_engine::NetworkEngine::new_record(epoch.parse().unwrap())
                .finish()
                .unwrap()
                .write_framed(std::fs::File::create(&path).unwrap())
                .unwrap();
            format!("--replay-networking={}", path.display())
        };
        let recorded = trace("recorded", RECORDED);
        if arm == "set" {
            refused(
                prepared_analysis(dir, None, None, &[&recorded]).unwrap_err(),
                &format!(
                    "the explicit virtual-time epoch 2026-01-01T00:00:00+00:00 (from --epoch or \
                     HERMIT_EPOCH) differs from the epoch {RECORDED_RFC3339} that \
                     --replay-networking"
                ),
            );
            return;
        }

        // The trace alone sets the trials' epoch.
        let analysis = prepared_analysis(dir, None, None, &[&recorded]).unwrap();
        assert_eq!(analysis.trial_epoch_for_test(), RECORDED_RFC3339);

        // With a preemption record from the same epoch it is accepted.
        let analysis = prepared_analysis(dir, Some(RECORDED), None, &[&recorded]).unwrap();
        assert_eq!(analysis.trial_epoch_for_test(), RECORDED_RFC3339);

        // A trace from another epoch than the record is refused, naming both.
        let other = trace("other", OTHER);
        refused(
            prepared_analysis(dir, Some(RECORDED), None, &[&other]).unwrap_err(),
            &format!(
                "was recorded under the virtual-time epoch {RECORDED_RFC3339} and \
                 --replay-networking"
            ),
        );

        // An explicit epoch other than the trace's is refused.
        refused(
            prepared_analysis(dir, None, None, &[&recorded, "--epoch", OTHER]).unwrap_err(),
            &format!("pass --epoch={RECORDED_RFC3339}"),
        );
    }

    /// Through `main`: `--run1-schedule` and `--run2-schedule` parse but have
    /// no implementation, so `hermit analyze` refuses them before any
    /// workspace or trial, naming the options that work. Before, `main`
    /// reached `unimplemented!()` and the process panicked (exit 101).
    #[test]
    fn analyze_refuses_the_unimplemented_schedule_inputs_before_any_trial() {
        for (options, named) in [
            (
                &["--run1-schedule=/nonexistent/run1.json"][..],
                "--run1-schedule",
            ),
            (
                &["--run2-schedule=/nonexistent/run2.json"][..],
                "--run2-schedule",
            ),
            (
                &[
                    "--run1-schedule=/nonexistent/run1.json",
                    "--run2-schedule=/nonexistent/run2.json",
                ][..],
                "--run1-schedule or --run2-schedule",
            ),
        ] {
            let mut argv = vec!["hermit", "analyze"];
            argv.extend(options);
            argv.extend(["--", crate::trial_test_program()]);
            let args = crate::app::Args::try_parse_from(&argv).unwrap();
            let crate::app::Subcommand::Analyze(mut analyze) = args.command else {
                panic!("{argv:?} is not analyze")
            };
            let error = analyze.main(&args.global).unwrap_err();
            refused(
                error,
                &format!(
                    "hermit analyze does not implement {named}. Identify a run by a preemption \
                     record (--run1-preemptions or --run2-preemptions"
                ),
            );
            assert!(
                analyze.tmp_dir.is_none(),
                "{options:?}: a workspace was created before the refusal"
            );
        }
    }

    /// A prefix search's trials as `RunData::launch` runs them: a trial the
    /// journal holds takes its recorded outcome; any other first asks the
    /// budget, then runs (here: `outcome`) and is journaled. Each trial's end
    /// and run go into `ends` and `runs`, as `phase5_prefix_search` keeps
    /// them for the bracket.
    struct JournaledPrefixTrials {
        journal: BTreeMap<usize, TrialEnd>,
        ends: Ends,
        runs: BTreeMap<(usize, MaybeTimeslice), String>,
    }

    impl JournaledPrefixTrials {
        fn new() -> Self {
            Self {
                journal: BTreeMap::new(),
                ends: Ends::new(),
                runs: BTreeMap::new(),
            }
        }

        fn trial(
            &mut self,
            budget: &Budget,
            prefix: usize,
            outcome: impl Fn(usize) -> TrialEnd,
        ) -> anyhow::Result<bool> {
            let end = match self.journal.get(&prefix) {
                Some(&end) => end,
                None => {
                    budget.start_trial()?;
                    let end = outcome(prefix);
                    self.journal.insert(prefix, end);
                    end
                }
            };
            self.ends.insert((prefix, None), end);
            self.runs
                .insert((prefix, None), format!("prefix_round_{prefix}"));
            Ok(end == TrialEnd::Met)
        }
    }

    /// A budget that ends a prefix search leaves a bracket whose lower prefix
    /// misses the target and whose upper prefix meets it, with the deciding
    /// event between them. Resumed with the journal of the trials it ran, the
    /// search runs only the trials it had not, and finds the event the
    /// uninterrupted search finds.
    #[test]
    fn a_budget_ends_the_prefix_search_at_a_bracket_and_a_resume_finds_the_same_event() {
        use crate::app::analyze::budget::TimeBudget;
        use crate::app::analyze::budget::TrialBudget;
        let (len, decision) = (37_710, 28_055);
        let outcome = |prefix: usize| {
            if prefix > decision {
                TrialEnd::Met
            } else {
                TrialEnd::Missed
            }
        };
        let mut uninterrupted_trials = 0;
        let uninterrupted = search_prefix_boundary(len, |prefix| {
            uninterrupted_trials += 1;
            Ok(outcome(prefix) == TrialEnd::Met)
        })
        .unwrap();

        let allowed = 7;
        let budget = Budget::new(
            TimeBudget::Off,
            TrialBudget::Limit(NonZeroU64::new(allowed).unwrap()),
        );
        let mut trials = JournaledPrefixTrials::new();
        let stopped = search_prefix_boundary(len, |prefix| trials.trial(&budget, prefix, outcome))
            .unwrap_err();
        let expired = stopped.downcast_ref::<BudgetExpired>().unwrap();
        assert_eq!(expired.kind, BudgetKind::TrialBudget);
        let bracket = prefix_bracket(&trials.ends, &trials.runs, None, len);
        let (misses, meets) = (bracket.misses.unwrap(), bracket.meets.unwrap());
        assert_eq!(outcome(misses), TrialEnd::Missed);
        assert_eq!(outcome(meets), TrialEnd::Met);
        assert!(misses <= decision && decision < meets, "{bracket:?}");
        assert_eq!(bracket.meets_run, Some(format!("prefix_round_{meets}")));

        let resumed_budget = Budget::default();
        let resumed =
            search_prefix_boundary(len, |prefix| trials.trial(&resumed_budget, prefix, outcome))
                .unwrap();
        assert_eq!(resumed, uninterrupted);
        assert_eq!(
            allowed + resumed_budget.trials_started(),
            uninterrupted_trials as u64
        );
    }

    /// A time budget ends the search the same way: no trial starts once the
    /// time is spent, whatever the trial budget.
    #[test]
    fn a_time_budget_ends_the_prefix_search_once_the_time_is_spent() {
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;

        use crate::app::analyze::budget::TimeBudget;
        use crate::app::analyze::budget::TrialBudget;
        let seconds = std::sync::Arc::new(AtomicU64::new(0));
        let clock = std::sync::Arc::clone(&seconds);
        let budget = Budget::with_clock(
            TimeBudget::Limit(std::time::Duration::from_secs(600)),
            TrialBudget::Off,
            std::sync::Arc::new(move || {
                std::time::Duration::from_secs(clock.load(Ordering::SeqCst))
            }),
        );
        let mut trials = JournaledPrefixTrials::new();
        let stopped = search_prefix_boundary(1000, |prefix| {
            // Every trial takes 250 s of the 600.
            let end = trials.trial(&budget, prefix, |prefix| {
                if prefix > 400 {
                    TrialEnd::Met
                } else {
                    TrialEnd::Missed
                }
            });
            seconds.fetch_add(250, Ordering::SeqCst);
            end
        })
        .unwrap_err();
        assert_eq!(
            stopped.downcast_ref::<BudgetExpired>().unwrap().kind,
            BudgetKind::TimeBudget
        );
        assert_eq!(budget.trials_started(), 3);
        let bracket = prefix_bracket(&trials.ends, &trials.runs, None, 1000);
        assert_eq!((bracket.misses, bracket.meets), (Some(375), Some(500)));
    }

    /// The bracket is the longest prefix whose trial missed the target and
    /// the shortest whose trial met it.
    #[test]
    fn a_bracket_rests_on_finished_trials() {
        let mut ends = Ends::new();
        let mut runs = BTreeMap::new();
        for (prefix, end) in [
            (0, TrialEnd::Missed),
            (10, TrialEnd::Missed),
            (30, TrialEnd::Met),
            (40, TrialEnd::Met),
        ] {
            ends.insert((prefix, None), end);
            runs.insert((prefix, None), format!("prefix_round_{prefix:03}"));
        }
        let bracket = prefix_bracket(&ends, &runs, None, 50);
        assert_eq!(bracket.misses, Some(10));
        assert_eq!(bracket.meets, Some(30));
        let said = describe_bracket(&bracket);
        assert!(
            said.contains(
                "replaying the first 10 of the target schedule's 50 events misses the target \
                 (prefix_round_010), and replaying the first 30 meets it (prefix_round_030). The \
                 deciding event is one of events #10 to #29 (20 events)"
            ),
            "{said}"
        );
        // Before any trial met the target there is no upper end.
        ends.retain(|_, end| *end != TrialEnd::Met);
        let open = prefix_bracket(&ends, &runs, None, 50);
        assert_eq!((open.misses, open.meets), (Some(10), None));
        assert!(
            describe_bracket(&open).contains("had not yet found a prefix"),
            "{}",
            describe_bracket(&open)
        );
    }

    /// A `--prefix-search` trial counts only if its replay followed its
    /// prefix. Here every trial whose prefix reaches past record event 26
    /// reports, in its run summary, that its replay left the schedule there
    /// (a `schedule_event` departure, `desync_notes`), while the outcomes
    /// alone would put the deciding event at #137. The search refuses at the
    /// first such trial, as `AnalyzeFailure::ReplayNotReproducible`, naming
    /// record event #26 and the trial, and establishes no deciding event: a
    /// partner team's `--prefix-search` named event #37981 although its
    /// replays had already desynced at #26084, #37836 and #37966. A
    /// departure on the prefix's last event refuses just the same: the
    /// prefix now guides that event exactly, a lone end included
    /// (`PreemptionRecord::replayed_prefix`), so the checker needs and gets
    /// no boundary exception. The control search, whose trials follow their
    /// prefixes and whose only note lies at the prefix's own end (where no
    /// event of the prefix is), still decides #137.
    #[test]
    fn a_prefix_trial_that_left_its_prefix_refuses_the_search_and_names_where() {
        use std::sync::Arc;

        use detcore_model::summary::DesyncKind;
        use detcore_model::summary::DesyncNote;
        use detcore_model::summary::RunSummary;

        use crate::app::analyze::rundata::TrialRunner;
        let (len, deciding, departed) = (200, 137, 26);
        let target = PreemptionRecord::from_sched_events(
            (0..len)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let note = |kind, record_event: usize| DesyncNote {
            kind,
            thread: Some(DetTid::from_raw(4)),
            record_event: Some(u64::try_from(record_event).unwrap()),
            checkpoints: Vec::new(),
            background_starts: Vec::new(),
            reported_at: None,
            message: format!("DESYNC first schedule event {record_event}"),
        };
        #[derive(Clone, Copy)]
        enum Departure {
            None,
            /// Past record event 26, at 26.
            Early,
            /// On the prefix's own last event.
            AtLast,
        }
        // A trial meets the target when its prefix holds the deciding event.
        let runner = |departing: Departure| {
            TrialRunner(Some(Arc::new(move |run: &mut RunData| {
                let replayed = run
                    .runopts
                    .det_opts
                    .det_config
                    .replay_schedule_from
                    .clone()
                    .unwrap();
                let prefix = PreemptionReader::new(&replayed)
                    .load_all()
                    .schedevents()
                    .len();
                std::fs::copy(&replayed, run.sched_path_out()).unwrap();
                run.finish_for_test(prefix > deciding, std::time::Duration::from_secs(1));
                let left_at = match departing {
                    Departure::None => None,
                    Departure::Early => (prefix > departed).then_some(departed),
                    Departure::AtLast => prefix.checked_sub(1),
                };
                let summary = if let Some(left_at) = left_at {
                    RunSummary {
                        schedevent_desynced: 1,
                        desync_notes: vec![note(DesyncKind::ScheduleEvent, left_at)],
                        ..Default::default()
                    }
                } else {
                    RunSummary {
                        desync_notes: vec![note(DesyncKind::GlobalTimeJumps, prefix)],
                        ..Default::default()
                    }
                };
                let path = run.runopts.summary_json.clone().unwrap();
                std::fs::write(path, serde_json::to_vec(&summary).unwrap()).unwrap();
                Ok(())
            })))
        };
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];

        let (mut departing, _departing_workspace) =
            analysis_in(&parent.path().join("departing"), &search);
        departing.trial_runner = runner(Departure::Early);
        let Err(error) = departing.phase5_prefix_search(&target) else {
            panic!("the search took the outcome of a trial that left its prefix");
        };
        assert!(
            matches!(
                error.downcast_ref::<AnalyzeFailure>(),
                Some(AnalyzeFailure::ReplayNotReproducible(_))
            ),
            "{error:#}"
        );
        let message = format!("{error:#}");
        for expected in [
            "prefix trial prefix_round_",
            "left them at record event #26 (ScheduleEvent, thread 4)",
            "no deciding event was established",
            "a count-only (soft) one included",
        ] {
            assert!(message.contains(expected), "no {expected:?}: {message}");
        }
        assert!(!message.contains("#137"), "{message}");

        // The last event gets no exception. A search whose trials depart
        // there refuses at its first nonempty prefix, naming that event.
        let (mut boundary, _boundary_workspace) =
            analysis_in(&parent.path().join("boundary"), &search);
        boundary.trial_runner = runner(Departure::AtLast);
        let Err(error) = boundary.phase5_prefix_search(&target) else {
            panic!("the search forgave a departure on the prefix's last event");
        };
        let message = format!("{error:#}");
        for expected in [
            "left them at record event #199 (ScheduleEvent, thread 4)",
            "no deciding event was established",
        ] {
            assert!(message.contains(expected), "no {expected:?}: {message}");
        }
        assert!(!message.contains("#137"), "{message}");

        let (mut following, _following_workspace) =
            analysis_in(&parent.path().join("following"), &search);
        following.trial_runner = runner(Departure::None);
        assert_eq!(
            following.phase5_prefix_search(&target).unwrap().decision,
            deciding
        );

        // A trial whose summary is gone cannot show that it followed its
        // prefix: the search refuses rather than take its outcome.
        let (mut unsummarized, _unsummarized_workspace) =
            analysis_in(&parent.path().join("unsummarized"), &search);
        let follow = runner(Departure::None).0.unwrap();
        unsummarized.trial_runner = TrialRunner(Some(Arc::new(move |run: &mut RunData| {
            follow(run)?;
            std::fs::remove_file(run.runopts.summary_json.as_ref().unwrap()).unwrap();
            Ok(())
        })));
        let Err(error) = unsummarized.phase5_prefix_search(&target) else {
            panic!("the search took the outcome of a trial whose summary is gone");
        };
        assert!(
            format!("{error:#}").contains("whether it followed its prefix is unknown"),
            "{error:#}"
        );
    }

    /// A run summary as `--summary-json` writes it: `desynced` counted
    /// departures, `notes`, and, when given, the count's sources (schedule
    /// events, recorded background starts the replay passed, unrecorded
    /// background starts). Written as JSON, so it can also hold what a summary
    /// written before the count had sources lacks.
    fn summary_with_sources(
        desynced: u64,
        sources: Option<[u64; 3]>,
        notes: &[serde_json::Value],
    ) -> Vec<u8> {
        let mut summary = serde_json::to_value(detcore_model::summary::RunSummary {
            schedevent_desynced: desynced,
            ..Default::default()
        })
        .unwrap();
        summary["desync_notes"] = serde_json::Value::Array(notes.to_vec());
        if let Some([schedule_events, passed, unrecorded]) = sources {
            summary["desync_sources"] = serde_json::json!({
                "schedule_events": schedule_events,
                "passed_background_starts": passed,
                "unrecorded_background_starts": unrecorded,
            });
        }
        serde_json::to_vec(&summary).unwrap()
    }

    /// A departure note of thread 4 of the kind serde names `kind`, placed at
    /// record event `record_event`.
    fn note_at(kind: &str, record_event: usize) -> serde_json::Value {
        let mut note = serde_json::to_value(detcore_model::summary::DesyncNote {
            kind: detcore_model::summary::DesyncKind::ScheduleEvent,
            thread: Some(DetTid::from_raw(4)),
            record_event: Some(u64::try_from(record_event).unwrap()),
            checkpoints: Vec::new(),
            background_starts: Vec::new(),
            reported_at: None,
            message: format!("DESYNC {kind} at record event #{record_event}"),
        })
        .unwrap();
        note["kind"] = serde_json::json!(kind);
        note
    }

    /// A trial runner for the 200-event target of the tests below, whose
    /// deciding event is #137: a trial meets the target when its prefix holds
    /// that event, and writes the run summary `summary` gives for its prefix
    /// length.
    fn summarizing_runner(
        summary: fn(usize) -> Vec<u8>,
    ) -> crate::app::analyze::rundata::TrialRunner {
        use std::sync::Arc;
        crate::app::analyze::rundata::TrialRunner(Some(Arc::new(move |run: &mut RunData| {
            let replayed = run
                .runopts
                .det_opts
                .det_config
                .replay_schedule_from
                .clone()
                .unwrap();
            let prefix = PreemptionReader::new(&replayed)
                .load_all()
                .schedevents()
                .len();
            std::fs::copy(&replayed, run.sched_path_out()).unwrap();
            run.finish_for_test(prefix > 137, std::time::Duration::from_secs(1));
            let path = run.runopts.summary_json.clone().unwrap();
            std::fs::write(path, summary(prefix)).unwrap();
            Ok(())
        })))
    }

    /// A trial whose summary places every departure it counts at or after the
    /// end of its prefix followed that prefix: such a departure concerns no
    /// event of the prefix, so the search takes the trial's outcome and
    /// decides, whether the departure lies at the prefix's end or past it.
    #[test]
    fn a_counted_departure_with_its_note_at_or_after_the_prefix_end_decides() {
        let target = PreemptionRecord::from_sched_events(
            (0..200)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];
        let at_the_end: fn(usize) -> Vec<u8> =
            |prefix| summary_with_sources(1, Some([1, 0, 0]), &[note_at("schedule_event", prefix)]);
        let past_the_end: fn(usize) -> Vec<u8> = |prefix| {
            summary_with_sources(1, Some([1, 0, 0]), &[note_at("schedule_event", prefix + 1)])
        };
        for (name, summary) in [("at_the_end", at_the_end), ("past_the_end", past_the_end)] {
            let (mut analysis, _workspace) = analysis_in(&parent.path().join(name), &search);
            analysis.trial_runner = summarizing_runner(summary);
            let decided = match analysis.phase5_prefix_search(&target) {
                Ok(decided) => decided,
                Err(error) => panic!(
                    "{name}: the search refused a trial whose only departure lies at or after \
                     its prefix's end: {error:#}"
                ),
            };
            assert_eq!(decided.decision, 137, "{name}");
        }
    }

    /// A trial that counts departures its summary does not attribute or place
    /// cannot be shown to have followed its prefix, and the search refuses by
    /// name: a summary that does not say what its count holds, as one written
    /// before the count had sources does not; sources that do not add up to
    /// the count; a source its notes do not place; and an unrecorded
    /// background start placed in the prefix, named there as a departure.
    #[test]
    fn an_unexplained_departure_count_refuses_by_name() {
        let target = PreemptionRecord::from_sched_events(
            (0..200)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];
        let unattributed: fn(usize) -> Vec<u8> = |_| summary_with_sources(1, None, &[]);
        let unsummed: fn(usize) -> Vec<u8> =
            |prefix| summary_with_sources(2, Some([1, 0, 0]), &[note_at("schedule_event", prefix)]);
        let unplaced: fn(usize) -> Vec<u8> = |_| summary_with_sources(1, Some([0, 0, 1]), &[]);
        let in_the_prefix: fn(usize) -> Vec<u8> = |_| {
            summary_with_sources(
                1,
                Some([0, 0, 1]),
                &[note_at("unrecorded_background_start", 0)],
            )
        };
        for (name, summary, expected) in [
            (
                "unattributed",
                unattributed,
                "but does not say what they were",
            ),
            ("unsummed", unsummed, "is not the sum of its sources"),
            (
                "unplaced",
                unplaced,
                "unrecorded background starts counted: 1, placed by its notes: 0",
            ),
            (
                "in_the_prefix",
                in_the_prefix,
                "left them at record event #0 (UnrecordedBackgroundStart, thread 4)",
            ),
        ] {
            let (mut analysis, _workspace) = analysis_in(&parent.path().join(name), &search);
            analysis.trial_runner = summarizing_runner(summary);
            let Err(error) = analysis.phase5_prefix_search(&target) else {
                panic!(
                    "{name}: the search took the outcome of a trial whose departures it cannot \
                     place"
                );
            };
            let message = format!("{error:#}");
            assert!(
                matches!(
                    error.downcast_ref::<AnalyzeFailure>(),
                    Some(AnalyzeFailure::ReplayNotReproducible(_))
                ),
                "{name}: {message}"
            );
            for fragment in [expected, "no deciding event was established"] {
                assert!(
                    message.contains(fragment),
                    "{name}: no {fragment:?}: {message}"
                );
            }
        }
    }

    /// A departure note the record gives no place cannot be shown to lie at or
    /// after the prefix's end, so it refuses the search by name even when no
    /// departure is counted.
    #[test]
    fn an_unplaced_departure_note_refuses_by_name() {
        let target = PreemptionRecord::from_sched_events(
            (0..200)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];
        let (mut analysis, _workspace) = analysis_in(&parent.path().join("unplaced"), &search);
        analysis.trial_runner = summarizing_runner(|_| {
            let mut note = note_at("schedule_event", 0);
            note["record_event"] = serde_json::Value::Null;
            summary_with_sources(0, None, &[note])
        });
        let Err(error) = analysis.phase5_prefix_search(&target) else {
            panic!(
                "the search took the outcome of a trial whose departure note has no place in the \
                 record"
            );
        };
        let message = format!("{error:#}");
        assert!(
            matches!(
                error.downcast_ref::<AnalyzeFailure>(),
                Some(AnalyzeFailure::ReplayNotReproducible(_))
            ),
            "{message}"
        );
        for fragment in [
            "left them at a place the record does not give",
            "no deciding event was established",
        ] {
            assert!(message.contains(fragment), "no {fragment:?}: {message}");
        }
    }

    /// A trial whose run summary cannot be parsed cannot be shown to have
    /// followed its prefix, so the search refuses with the parse error, naming
    /// the trial and its summary.
    #[test]
    fn an_unparseable_run_summary_refuses_by_name() {
        let target = PreemptionRecord::from_sched_events(
            (0..200)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];
        let (mut analysis, _workspace) = analysis_in(&parent.path().join("unparseable"), &search);
        analysis.trial_runner = summarizing_runner(|_| b"not a run summary".to_vec());
        let Err(error) = analysis.phase5_prefix_search(&target) else {
            panic!("the search took the outcome of a trial whose run summary cannot be parsed");
        };
        let message = format!("{error:#}");
        assert!(message.contains("cannot parse prefix trial"), "{message}");
        assert!(
            error.chain().any(|cause| cause.is::<serde_json::Error>()),
            "no JSON parse error in the chain: {message}"
        );
    }

    /// An untaken-starts note placed at `record_event`, listing one recorded
    /// background start there that the replay passed.
    fn passed_start_note_at(record_event: usize) -> serde_json::Value {
        let mut note = note_at("untaken_background_starts", record_event);
        note["background_starts"] = serde_json::json!([{
            "thread": 4,
            "call": 1,
            "after": record_event,
            "passed_at": {"event": record_event, "record_event": record_event},
        }]);
        note
    }

    /// A trial whose one counted departure is a recorded background start the
    /// replay passed, placed by its untaken-starts note at the prefix's end,
    /// followed its prefix: the search decides.
    #[test]
    fn a_passed_start_placed_at_the_prefix_end_decides() {
        let target = PreemptionRecord::from_sched_events(
            (0..200)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];
        let (mut analysis, _workspace) = analysis_in(&parent.path().join("passed"), &search);
        analysis.trial_runner = summarizing_runner(|prefix| {
            summary_with_sources(1, Some([0, 1, 0]), &[passed_start_note_at(prefix)])
        });
        let decided = match analysis.phase5_prefix_search(&target) {
            Ok(decided) => decided,
            Err(error) => panic!(
                "the search refused a trial whose only departure, a passed background start, lies \
                 at the prefix's end: {error:#}"
            ),
        };
        assert_eq!(decided.decision, 137);
    }

    /// A trial whose one counted departure is a call begun where the record
    /// starts none, placed by its note at the prefix's end, followed its
    /// prefix: the search decides.
    #[test]
    fn an_unrecorded_start_placed_at_the_prefix_end_decides() {
        let target = PreemptionRecord::from_sched_events(
            (0..200)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];
        let (mut analysis, _workspace) = analysis_in(&parent.path().join("unrecorded"), &search);
        analysis.trial_runner = summarizing_runner(|prefix| {
            summary_with_sources(
                1,
                Some([0, 0, 1]),
                &[note_at("unrecorded_background_start", prefix)],
            )
        });
        let decided = match analysis.phase5_prefix_search(&target) {
            Ok(decided) => decided,
            Err(error) => panic!(
                "the search refused a trial whose only departure, an unrecorded background start, \
                 lies at the prefix's end: {error:#}"
            ),
        };
        assert_eq!(decided.decision, 137);
    }

    /// A source whose counted departures no note places refuses the search by
    /// name: passed recorded background starts without an untaken-starts note,
    /// and schedule events without the note of the first.
    #[test]
    fn a_source_its_notes_do_not_place_refuses_by_name() {
        let target = PreemptionRecord::from_sched_events(
            (0..200)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];
        let passed: fn(usize) -> Vec<u8> = |_| summary_with_sources(1, Some([0, 1, 0]), &[]);
        let schedule: fn(usize) -> Vec<u8> = |_| summary_with_sources(1, Some([1, 0, 0]), &[]);
        for (name, summary, expected) in [
            (
                "passed",
                passed,
                "passed recorded background starts counted: 1, placed by its notes: 0",
            ),
            (
                "schedule",
                schedule,
                "schedule events counted: 1, placed by its notes: 0",
            ),
        ] {
            let (mut analysis, _workspace) = analysis_in(&parent.path().join(name), &search);
            analysis.trial_runner = summarizing_runner(summary);
            let Err(error) = analysis.phase5_prefix_search(&target) else {
                panic!(
                    "{name}: the search took the outcome of a trial whose source its notes do not \
                     place"
                );
            };
            let message = format!("{error:#}");
            assert!(
                matches!(
                    error.downcast_ref::<AnalyzeFailure>(),
                    Some(AnalyzeFailure::ReplayNotReproducible(_))
                ),
                "{name}: {message}"
            );
            for fragment in [expected, "no deciding event was established"] {
                assert!(
                    message.contains(fragment),
                    "{name}: no {fragment:?}: {message}"
                );
            }
        }
    }

    /// Desync sources whose sum passes `u64::MAX` refuse the search by name,
    /// naming the overflow, never wrapping the sum into a match or panicking on
    /// it. The summary's notes, all at the prefix's end, would otherwise place
    /// every source.
    #[test]
    fn an_overflowing_desync_source_sum_refuses_by_name() {
        let target = PreemptionRecord::from_sched_events(
            (0..200)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        let parent = tempfile::tempdir().unwrap();
        let search = ["--target-stdout=FAILED", "--prefix-search"];
        let (mut analysis, _workspace) = analysis_in(&parent.path().join("overflow"), &search);
        analysis.trial_runner = summarizing_runner(|prefix| {
            summary_with_sources(
                1,
                Some([u64::MAX, 1, 1]),
                &[
                    note_at("schedule_event", prefix),
                    passed_start_note_at(prefix),
                    note_at("unrecorded_background_start", prefix),
                ],
            )
        });
        let Err(error) = analysis.phase5_prefix_search(&target) else {
            panic!(
                "the search took the outcome of a trial whose desync sources overflow their \
                 sum"
            );
        };
        let message = format!("{error:#}");
        assert!(
            matches!(
                error.downcast_ref::<AnalyzeFailure>(),
                Some(AnalyzeFailure::ReplayNotReproducible(_))
            ),
            "{message}"
        );
        for fragment in [
            "gives desync sources whose sum overflows (18446744073709551615 schedule events",
            "no deciding event was established",
        ] {
            assert!(message.contains(fragment), "no {fragment:?}: {message}");
        }
    }

    /// The options of an analysis of `/bin/true` in a fresh workspace under
    /// `parent`, with `extra` options.
    fn analysis_in(parent: &Path, extra: &[&str]) -> (AnalyzeOpts, Workspace) {
        let tmp_dir = format!("--tmp-dir={}", parent.display());
        let mut argv = vec!["analyze", tmp_dir.as_str()];
        argv.extend(extra);
        argv.extend(["--", "--chaos", "/bin/true"]);
        let mut options = AnalyzeOpts::try_parse_from(argv).unwrap();
        let workspace = options.phase0_initialize(Retention::Remove).unwrap();
        (options, workspace)
    }

    /// A partial report says that it is partial, why, which phase was
    /// running, its bracket, and the command that resumes the analysis; it
    /// exits 120 and keeps the workspace.
    #[test]
    fn a_partial_report_says_why_where_and_how_to_resume() {
        let parent = tempfile::tempdir().unwrap();
        let report_file = parent.path().join("report.json");
        let report = format!("--report-file={}", report_file.display());
        let (mut options, _workspace) =
            analysis_in(parent.path(), &[report.as_str(), "--trial-budget=1"]);
        options.budget = Budget::new(options.time_budget, options.trial_budget);
        options.budget.start_trial().unwrap();
        let expired = options.budget.start_trial().unwrap_err();
        options.progress.phase(Phase::PrefixSearch);
        let mut ends = Ends::new();
        ends.insert((100, None), TrialEnd::Missed);
        ends.insert((200, None), TrialEnd::Met);
        let runs = BTreeMap::from([
            ((100, None), "prefix_round_004".to_owned()),
            ((200, None), "prefix_round_003".to_owned()),
        ]);
        let bracket = prefix_bracket(&ends, &runs, None, 300);
        options.progress.bracket(bracket.clone());

        let status = options.report_partial(expired).unwrap();
        assert_eq!(
            status,
            ExitStatus::Exited(hermit::HERMIT_ANALYZE_PARTIAL_EXIT)
        );
        assert!(options.partial_report_written);
        let written: Report =
            serde_json::from_str(&std::fs::read_to_string(&report_file).unwrap()).unwrap();
        let partial = written.partial.unwrap();
        assert_eq!(partial.reason, BudgetKind::TrialBudget);
        assert_eq!(partial.phase, Phase::PrefixSearch);
        assert_eq!(partial.bracket, Some(bracket));
        assert_eq!(partial.runs_started, 1);
        assert_eq!(partial.trial_budget, Some(1));
        assert_eq!(&partial.workspace, options.tmp_dir.as_ref().unwrap());
        assert!(
            partial
                .resume_command
                .contains(&format!("--resume={}", partial.workspace.display())),
            "{}",
            partial.resume_command
        );
        for said in [
            "PARTIAL RESULT. hermit analyze reached its --trial-budget (1 runs)",
            "while searching the target schedule's prefixes (--prefix-search)",
            "The deciding event is one of events #100 to #199 (100 events)",
            "The workspace is kept",
        ] {
            assert!(
                written.header.contains(said),
                "{said:?} not in {}",
                written.header
            );
        }
    }

    /// A resume refuses an analysis whose guest would start with another
    /// environment or in another working directory, though its command line
    /// is the same: a bare `--env NAME` takes the value from Hermit's own
    /// environment, and a relative path resolves against the working
    /// directory. Only the names of changed variables are said; their values
    /// are not kept.
    #[test]
    fn a_resume_refuses_another_guest_environment_or_working_directory() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        const MODE: &str = "HERMIT_TEST_RESUME_MODE";
        let identity = || {
            AnalyzeOpts::try_parse_from([
                "analyze",
                "--analyze-seed=7",
                "--",
                "--base-env=minimal",
                "--env",
                MODE,
                "--",
                "/bin/true",
            ])
            .unwrap()
            .identity()
            .unwrap()
        };
        // SAFETY: this test runs alone in its process (`rerun_alone`).
        unsafe { std::env::set_var(MODE, "A") };
        let first = identity();
        assert_eq!(first.differences(&identity()), Vec::<String>::new());
        assert!(
            first
                .guest_env
                .iter()
                .any(|(name, value)| name == MODE && value != "A"),
            "{:?}",
            first.guest_env
        );
        unsafe { std::env::set_var(MODE, "B") };
        let second = identity();
        assert_eq!(
            first.differences(&second),
            [format!("the guest environment: {MODE} changed")]
        );
        let elsewhere = tempfile::tempdir().unwrap();
        let before = std::env::current_dir().unwrap();
        std::env::set_current_dir(elsewhere.path()).unwrap();
        let third = identity();
        std::env::set_current_dir(before).unwrap();
        let moved = second.differences(&third);
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert!(
            moved[0].starts_with("the guest working directory: recorded ")
                && moved[0].ends_with(&format!(
                    ", now {}",
                    std::fs::canonicalize(elsewhere.path()).unwrap().display()
                )),
            "{moved:?}"
        );
    }

    /// The command that resumes an analysis replaces analyze's own
    /// `--resume`, in either form, and keeps every argument after analyze's
    /// `--` as it is: the `hermit run` arguments and the guest's, whose own
    /// `--resume checkpoint` or `--resume=x` is not analyze's.
    #[test]
    fn the_resume_command_keeps_the_guests_arguments() {
        let args = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let resumed = |line: &str| {
            let argv = args(line)
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect();
            shell_words::split(&resume_command_from(argv, Path::new("/ws/new"))).unwrap()
        };
        // A global option's value can be the word `analyze`: the subcommand
        // is where hermit's parser finds it, not the first such word.
        assert_eq!(
            resumed(
                "hermit --log-file analyze analyze --prefix-search -- --base-env=minimal -- /bin/prog --resume"
            ),
            args(
                "hermit --log-file analyze analyze --resume=/ws/new --prefix-search -- --base-env=minimal -- /bin/prog --resume"
            )
        );
        assert_eq!(
            resumed("hermit -l debug analyze --resume=/ws/old -- /bin/prog"),
            args("hermit -l debug analyze --resume=/ws/new -- /bin/prog")
        );
        // A guest argument that is not UTF-8 keeps its bytes.
        let mut argv: Vec<std::ffi::OsString> = args("hermit analyze -- /bin/prog")
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        argv.push(std::os::unix::ffi::OsStringExt::from_vec(
            b"x\xffy'z".to_vec(),
        ));
        let command = resume_command_from(argv, Path::new("/ws/new"));
        assert!(
            command.ends_with(" -- /bin/prog $'x\\xffy\\'z'"),
            "{command}"
        );
        assert_eq!(
            resumed(
                "hermit analyze --resume /ws/old --prefix-search -- --base-env=minimal -- \
                 /bin/prog --resume checkpoint --resume=x"
            ),
            args(
                "hermit analyze --resume=/ws/new --prefix-search -- --base-env=minimal -- \
                 /bin/prog --resume checkpoint --resume=x"
            )
        );
        assert_eq!(
            resumed(
                "hermit --log=info analyze --prefix-search --resume=/ws/old -- /bin/prog --resume"
            ),
            args(
                "hermit --log=info analyze --resume=/ws/new --prefix-search -- /bin/prog --resume"
            )
        );
        assert_eq!(
            resumed("hermit analyze -- /bin/prog"),
            args("hermit analyze --resume=/ws/new -- /bin/prog")
        );
    }

    /// An environment variable's name is kept byte for byte: two names that
    /// differ only in bytes that are not UTF-8 stay two names, and a resume
    /// that finds the value under the other one is refused, naming both.
    #[test]
    fn guest_environment_names_are_kept_byte_for_byte() {
        use std::os::unix::ffi::OsStrExt;
        let name = |bytes: &[u8]| environment_name(std::ffi::OsStr::from_bytes(bytes));
        assert_eq!(name(b"MODE"), "MODE");
        assert_eq!(name(b"MODE\xff"), "MODE\\xff");
        assert_ne!(name(b"MODE\xff"), name(b"MODE\xfe"));
        // An escaped name keeps a backslash; one written with a backslash is
        // escaped too, so it cannot read as another name's escape.
        assert_ne!(name(b"MODE\\xff"), name(b"MODE\xff"));
        let identity =
            AnalyzeOpts::try_parse_from(["analyze", "--analyze-seed=7", "--", "/bin/true"])
                .unwrap()
                .identity()
                .unwrap();
        let holding = |bytes: &[u8]| {
            let mut identity = identity.clone();
            identity.guest_env = vec![(name(bytes), "digest of A".to_owned())];
            identity
        };
        assert_eq!(
            holding(b"MODE\xff").differences(&holding(b"MODE\xfe")),
            ["the guest environment: MODE\\xfe set, MODE\\xff unset"]
        );
    }

    /// A bracket whose shortest prefix known to meet the target is the empty
    /// one is scheduler-alone evidence, not a range of events: a partial
    /// report says so, names no event range and exits 120. Before, it
    /// formatted `meets - 1` with `meets` 0.
    #[test]
    fn a_partial_report_with_the_empty_prefix_meeting_names_no_range() {
        let parent = tempfile::tempdir().unwrap();
        let report_file = parent.path().join("report.json");
        let report = format!("--report-file={}", report_file.display());
        let (mut options, _workspace) =
            analysis_in(parent.path(), &[report.as_str(), "--trial-budget=1"]);
        options.budget = Budget::new(options.time_budget, options.trial_budget);
        options.budget.start_trial().unwrap();
        let expired = options.budget.start_trial().unwrap_err();
        options.progress.phase(Phase::PrefixSearch);
        let mut ends = Ends::new();
        ends.insert((0, None), TrialEnd::Met);
        let runs = BTreeMap::from([((0, None), "prefix_round_001".to_owned())]);
        let bracket = prefix_bracket(&ends, &runs, None, 300);
        assert_eq!((bracket.misses, bracket.meets), (None, Some(0)));
        options.progress.bracket(bracket);

        let status = options.report_partial(expired).unwrap();
        assert_eq!(
            status,
            ExitStatus::Exited(hermit::HERMIT_ANALYZE_PARTIAL_EXIT)
        );
        let written: Report =
            serde_json::from_str(&std::fs::read_to_string(&report_file).unwrap()).unwrap();
        assert_eq!(written.verdict, Verdict::Partial);
        assert!(
            written.header.contains(
                "The prefix search had found that replaying none of the target schedule's 300 \
                 events meets the target (prefix_round_001), continuing without chaos without PMU \
                 timeslices: there the target is reproduced without the target schedule, which \
                 localizes no event."
            ),
            "{}",
            written.header
        );
        assert!(!written.header.contains("events #"), "{}", written.header);
    }

    /// A resumed analysis restarts its search from the interval the earlier
    /// invocation recorded, with its trial count and warnings, when that
    /// interval is of the same endpoints and its two files hold what it
    /// names; otherwise the search starts from its endpoints.
    #[test]
    fn a_resume_restarts_the_search_only_from_a_whole_interval_of_its_endpoints() {
        let parent = tempfile::tempdir().unwrap();
        let (mut options, _workspace) = analysis_in(parent.path(), &[]);
        options.progress.phase(Phase::Bisect);
        let events = |tids: &[i32]| -> Vec<SchedEvent> {
            tids.iter()
                .map(|&tid| SchedEvent::branches(DetTid::from_raw(tid), 1))
                .collect()
        };
        let (baseline, target) = (events(&[3, 3, 5, 5]), events(&[5, 5, 3, 3]));
        let endpoints = events_digest(&[&baseline, &target]);
        let (passing, failing) = (events(&[3, 5, 3, 5]), events(&[3, 5, 5, 3]));
        let mut interval = IntervalFiles::new(options.tmp_dir.as_ref().unwrap());
        interval.record(
            &options,
            Some(3),
            [&passing, &failing],
            Some((2, 1)),
            Some(SearchState {
                endpoints: endpoints.clone(),
                event_level: true,
                trials: 7,
            }),
        );
        options.resumed_progress = Some(options.progress.snapshot());

        let (resume, pass, resumed_passing, resumed_failing) =
            options.resumable_interval(&endpoints).unwrap();
        assert_eq!(pass, 3);
        assert_eq!(resume.trials, 7);
        assert!(resume.event_level);
        assert_eq!(resumed_passing, passing);
        assert_eq!(resumed_failing, failing);

        // A search between other endpoints starts over.
        assert!(options.resumable_interval("another digest").is_none());
        // So does one whose file no longer holds what the interval names.
        let recorded = options.progress.snapshot().interval.unwrap();
        options
            .write_trial_schedule_from(events(&[5, 3, 3, 5]), &[], &recorded.passing)
            .unwrap();
        assert!(options.resumable_interval(&endpoints).is_none());
        // And one recorded before the search's first pass, which has no state.
        interval.record(&options, None, [&baseline, &target], None, None);
        options.resumed_progress = Some(options.progress.snapshot());
        assert!(options.resumable_interval(&endpoints).is_none());
        // A damaged workspace starts over too, without a panic: a truncated
        // interval file, and a missing one.
        let state = || SearchState {
            endpoints: endpoints.clone(),
            event_level: true,
            trials: 7,
        };
        interval.record(
            &options,
            Some(3),
            [&passing, &failing],
            Some((2, 1)),
            Some(state()),
        );
        options.resumed_progress = Some(options.progress.snapshot());
        assert!(options.resumable_interval(&endpoints).is_some());
        let recorded = options.progress.snapshot().interval.unwrap();
        let whole = std::fs::read(&recorded.passing).unwrap();
        std::fs::write(&recorded.passing, &whole[..whole.len() / 2]).unwrap();
        assert!(options.resumable_interval(&endpoints).is_none());
        interval.record(
            &options,
            Some(3),
            [&passing, &failing],
            Some((2, 1)),
            Some(state()),
        );
        options.resumed_progress = Some(options.progress.snapshot());
        let recorded = options.progress.snapshot().interval.unwrap();
        std::fs::remove_file(&recorded.failing).unwrap();
        assert!(options.resumable_interval(&endpoints).is_none());
    }

    /// A budget hit after the search finished, during its final replays,
    /// reports no decision: only those replays, once they repeat the search's
    /// outcomes, let analyze report one (main's completed-outcome rule). The
    /// report's event fields stay empty, it says why, and analyze exits 120.
    #[test]
    fn a_budget_hit_during_the_final_replays_reports_no_decision() {
        let parent = tempfile::tempdir().unwrap();
        let report_file = parent.path().join("report.json");
        let report = format!("--report-file={}", report_file.display());
        let (mut options, _workspace) =
            analysis_in(parent.path(), &[report.as_str(), "--time-budget=30m"]);
        options.budget = Budget::new(options.time_budget, options.trial_budget);
        options.progress.phase(Phase::StackTraces);
        let expired = BudgetExpired {
            kind: BudgetKind::TimeBudget,
            cut: Some("final_target_for_stacktraces".to_owned()),
        };

        let status = options.report_partial(expired).unwrap();
        assert_eq!(
            status,
            ExitStatus::Exited(hermit::HERMIT_ANALYZE_PARTIAL_EXIT)
        );
        let written: Report =
            serde_json::from_str(&std::fs::read_to_string(&report_file).unwrap()).unwrap();
        assert_eq!(written.verdict, Verdict::Partial);
        assert!(written.critical_event1.is_none());
        assert!(written.critical_event2.is_none());
        assert!(written.deciding_event.is_none());
        let partial = written.partial.unwrap();
        assert_eq!(partial.phase, Phase::StackTraces);
        assert_eq!(
            partial.stacks,
            "not taken: the budget ran out during the final replays; --resume takes them"
        );
        assert!(
            written.header.contains(
                "its final replays, which must repeat its outcomes before analyze reports a \
                 decision, did not finish within the budget, so this report names none"
            ),
            "{}",
            written.header
        );
    }

    /// The same, through the real cut path: a prefix search with a trial
    /// runner in place of the guest and `--trial-budget` set to the trials the
    /// search takes, so the budget runs out at the first stack-trace run
    /// (`final_target_for_stacktraces`), and `end_on_budget` reports it as
    /// `analyze` does. The report names no decision, as above. Resumed
    /// through the journal, the analysis answers the search's trials from it
    /// and finishes with the deciding event, once its final replays ran.
    #[test]
    fn a_trial_budget_that_ends_at_the_final_replays_reports_no_decision() {
        use std::sync::Arc;
        use std::sync::Mutex;

        use crate::app::analyze::rundata::TrialRunner;
        let (len, deciding) = (200, 137);
        let target = PreemptionRecord::from_sched_events(
            (0..len)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        // A trial meets the target when its prefix holds the deciding event.
        let runner = |names: Arc<Mutex<Vec<String>>>| {
            TrialRunner(Some(Arc::new(move |run: &mut RunData| {
                names.lock().unwrap().push(run.name().to_owned());
                let replayed = run
                    .runopts
                    .det_opts
                    .det_config
                    .replay_schedule_from
                    .clone()
                    .unwrap();
                let prefix = PreemptionReader::new(&replayed)
                    .load_all()
                    .schedevents()
                    .len();
                // A completed run records the schedule it ran, which main's
                // completed-outcome checks read: here, the one it replayed.
                std::fs::copy(&replayed, run.sched_path_out()).unwrap();
                run.finish_for_test(prefix > deciding, std::time::Duration::from_secs(1));
                Ok(())
            })))
        };
        let search = ["--target-stdout=FAILED", "--prefix-search"];

        // How many trials the search takes, uninterrupted.
        let parent = tempfile::tempdir().unwrap();
        let counted = Arc::new(Mutex::new(Vec::new()));
        let (mut uninterrupted, _uninterrupted_workspace) =
            analysis_in(&parent.path().join("uninterrupted"), &search);
        uninterrupted.start_checkpoint().unwrap();
        uninterrupted.trial_runner = runner(counted.clone());
        assert_eq!(
            uninterrupted
                .phase5_prefix_search(&target)
                .unwrap()
                .decision,
            deciding
        );
        let search_trials = counted.lock().unwrap().len();

        let report_file = parent.path().join("report.json");
        let report = format!("--report-file={}", report_file.display());
        let budget = format!("--trial-budget={search_trials}");
        let mut args = search.to_vec();
        args.extend([report.as_str(), budget.as_str()]);
        let (mut options, mut workspace) = analysis_in(&parent.path().join("first"), &args);
        workspace.keep("the resumed analysis owns it");
        options.start_checkpoint().unwrap();
        options.budget = Budget::new(options.time_budget, options.trial_budget);
        let ran = Arc::new(Mutex::new(Vec::new()));
        options.trial_runner = runner(ran.clone());
        let result = options
            .phase5_prefix_search(&target)
            .and_then(|decision| options.phase6_record_prefix_outputs(decision))
            .map(|_| ExitStatus::SUCCESS);
        let status = options.end_on_budget(result).unwrap();
        assert_eq!(
            status,
            ExitStatus::Exited(hermit::HERMIT_ANALYZE_PARTIAL_EXIT)
        );
        // The search ran to its end; the stack-trace run never started.
        assert_eq!(ran.lock().unwrap().len(), search_trials);
        assert!(
            !ran.lock()
                .unwrap()
                .iter()
                .any(|name| name == "final_target_for_stacktraces")
        );
        let written: Report =
            serde_json::from_str(&std::fs::read_to_string(&report_file).unwrap()).unwrap();
        assert_eq!(written.verdict, Verdict::Partial);
        assert!(written.deciding_event.is_none());
        assert!(written.critical_event1.is_none());
        assert!(written.critical_event2.is_none());
        assert!(
            !written.header.contains(&format!("event #{deciding}")),
            "{}",
            written.header
        );
        let partial = written.partial.unwrap();
        assert_eq!(partial.reason, BudgetKind::TrialBudget);
        assert_eq!(partial.phase, Phase::StackTraces);
        assert_eq!(
            partial.stacks,
            "not taken: the budget ran out during the final replays; --resume takes them"
        );

        // Resumed, the search's trials come from the journal and only the
        // stack-trace runs run.
        let path = workspace.path().to_path_buf();
        let resume = format!("--resume={}", path.display());
        let mut argv = vec!["analyze", resume.as_str()];
        argv.extend(search);
        argv.extend(["--", "--chaos", "/bin/true"]);
        let mut resumed = AnalyzeOpts::try_parse_from(argv).unwrap();
        let resumed_workspace = resumed.phase0_resume(&path).unwrap();
        let resumed_ran = Arc::new(Mutex::new(Vec::new()));
        resumed.trial_runner = runner(resumed_ran.clone());
        let decision = resumed.phase5_prefix_search(&target).unwrap();
        assert_eq!(resumed.journal.answered() as usize, search_trials);
        assert!(resumed_ran.lock().unwrap().is_empty());
        let complete = resumed.phase6_record_prefix_outputs(decision).unwrap();
        assert!(complete.partial.is_none());
        assert_eq!(
            complete.critical_event1.map(|event| event.event_index),
            Some(deciding)
        );
        assert_eq!(
            resumed_ran.lock().unwrap().first().map(String::as_str),
            Some("final_target_for_stacktraces")
        );
        drop(resumed_workspace);
        drop(workspace);
    }

    /// The default search's partial report names its pair of schedules, the
    /// first event at which they differ and the commands that replay them,
    /// and says when the stack traces did not fit the grace period.
    #[test]
    fn a_partial_bisection_names_its_pair_and_why_it_took_no_stacks() {
        let parent = tempfile::tempdir().unwrap();
        let (mut options, _workspace) = analysis_in(parent.path(), &["--time-budget=30m"]);
        options.budget = Budget::new(options.time_budget, options.trial_budget);
        options
            .endpoints
            .record(std::time::Duration::from_secs(400), None);
        options.progress.phase(Phase::Bisect);
        let events = |tids: &[i32]| -> Vec<SchedEvent> {
            tids.iter()
                .map(|&tid| SchedEvent::branches(DetTid::from_raw(tid), 1))
                .collect()
        };
        let mut interval = IntervalFiles::new(options.tmp_dir.as_ref().unwrap());
        interval.record(
            &options,
            Some(3),
            [&events(&[3, 3, 5, 3]), &events(&[3, 3, 3, 5])],
            Some((2, 1)),
            None,
        );
        let recorded = options.progress.snapshot().interval.unwrap();
        assert_eq!(recorded.common_prefix, 2);
        assert!(recorded.passing.is_file() && recorded.failing.is_file());

        let expired = BudgetExpired {
            kind: BudgetKind::TimeBudget,
            cut: Some("bisect_round_009".to_owned()),
        };
        assert_eq!(
            options.report_partial(expired).unwrap(),
            ExitStatus::Exited(hermit::HERMIT_ANALYZE_PARTIAL_EXIT)
        );
        let progress = options.progress.snapshot();
        assert_eq!(progress.interval, Some(recorded));
        // Two replays of a 400 s endpoint do not fit min(120 s, 5% of 30 min).
        let partial_stacks = options
            .partial_stacks(progress.interval.as_ref().unwrap())
            .1;
        assert!(
            partial_stacks.starts_with(
                "not taken: two replays as slow as the slowest endpoint run (400 s) do not fit \
                 the grace period of 90 s"
            ),
            "{partial_stacks}"
        );
    }

    /// `--resume` and the budgets are refused with `--image`, by name and
    /// before any workspace: a resume cannot show an image's guest unchanged.
    /// Without `--image`, or with it and neither, nothing is refused.
    #[test]
    fn a_resume_or_a_budget_is_refused_with_an_image() {
        let options = |extra: &[&str], run: &[&str]| {
            let mut argv = vec!["analyze"];
            argv.extend(extra);
            argv.push("--");
            argv.extend(run);
            AnalyzeOpts::try_parse_from(argv).unwrap()
        };
        let image = ["--image=app:latest", "/app/run"];
        for (extra, named) in [
            (&["--resume=/nonexistent"][..], "--resume"),
            (&["--time-budget=30m"][..], "--time-budget"),
            (&["--trial-budget=3"][..], "--trial-budget"),
            (
                &[
                    "--trial-budget=3",
                    "--time-budget=1h",
                    "--resume=/nonexistent",
                ][..],
                "--resume, --time-budget and --trial-budget",
            ),
        ] {
            let error = options(extra, &image)
                .refuse_resume_with_image()
                .unwrap_err();
            assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
            let message = format!("{error:#}");
            assert!(
                message.starts_with(&format!("{named} is refused with --image=app:latest: ")),
                "{message}"
            );
        }
        options(&[], &image).refuse_resume_with_image().unwrap();
        options(&["--trial-budget=3"], &["/app/run"])
            .refuse_resume_with_image()
            .unwrap();

        // Through analyze's preflight, before a workspace exists.
        let argv = [
            "hermit",
            "analyze",
            "--trial-budget=3",
            "--",
            image[0],
            image[1],
        ];
        let args = crate::app::Args::try_parse_from(argv).unwrap();
        let crate::app::Subcommand::Analyze(mut analysis) = args.command else {
            panic!("{argv:?} is not analyze")
        };
        let error = analysis.main(&args.global).unwrap_err();
        assert!(
            format!("{error:#}").starts_with("--trial-budget is refused with --image=app:latest"),
            "{error:#}"
        );
        assert_eq!(analysis.tmp_dir, None, "no workspace was created");
    }

    /// An `--image` guest's program is in the image, so the identity takes no
    /// host file for it, even one at the path the run arguments name; nor does
    /// an image that supplies its program from its Entrypoint/Cmd fail or
    /// panic, though its config is not read before a run materializes it.
    #[test]
    fn an_image_guest_takes_no_host_file_for_its_program() {
        let identity = |run: &[&str]| {
            let mut argv = vec!["analyze", "--"];
            argv.extend(run);
            let mut options = AnalyzeOpts::try_parse_from(argv).unwrap();
            options.analyze_seed = Some(1);
            options.identity().unwrap()
        };
        assert!(identity(&["/bin/sh"]).program.is_some(), "a host program");
        assert_eq!(identity(&["--image=app:latest", "/bin/sh"]).program, None);
        let default = identity(&["--image=app:latest"]);
        assert_eq!(default.program, None);
        assert_eq!(default.run_args, ["--image=app:latest"]);
    }

    /// A resume refuses an analysis of something else, names what differs,
    /// and says how to start over; the same analysis resumes, with the seed
    /// the first invocation drew.
    #[test]
    fn a_resume_refuses_another_analysis_and_says_how_to_start_over() {
        let parent = tempfile::tempdir().unwrap();
        let (mut first, mut workspace) = analysis_in(
            parent.path(),
            &["--target-stdout=FAILED", "--prefix-search"],
        );
        workspace.keep("the resumed analysis owns it");
        first.start_checkpoint().unwrap();
        let drawn = first.analyze_seed.unwrap();
        let path = workspace.path().to_path_buf();
        let resume = format!("--resume={}", path.display());

        for (options, differs) in [
            (
                vec!["--target-stdout=PASSED", "--prefix-search"],
                "the target --target-stdout: recorded FAILED, now PASSED",
            ),
            (
                vec!["--target-stdout=FAILED"],
                "the search option --prefix-search: recorded true, now false",
            ),
        ] {
            let mut argv = vec!["analyze", resume.as_str()];
            argv.extend(options);
            argv.extend(["--", "--chaos", "/bin/true"]);
            let mut again = AnalyzeOpts::try_parse_from(argv).unwrap();
            let error = again.phase0_resume(&path).unwrap_err();
            assert!(error.downcast_ref::<PolicyRefusal>().is_some(), "{error:#}");
            let message = format!("{error:#}");
            assert!(message.contains(differs), "{message}");
            assert!(
                message.contains("To continue anyway, run the same command without --resume"),
                "{message}"
            );
        }
        let mut argv = vec!["analyze", resume.as_str()];
        argv.extend(["--target-stdout=FAILED", "--prefix-search"]);
        argv.extend(["--", "--chaos", "/bin/true"]);
        let mut same = AnalyzeOpts::try_parse_from(argv).unwrap();
        let resumed = same.phase0_resume(&path).unwrap();
        assert_eq!(same.analyze_seed, Some(drawn));
        assert_eq!(same.tmp_dir.as_deref(), Some(path.as_path()));
        assert!(same.journal.is_on());
        drop(resumed);
        drop(workspace);
    }

    /// A resumed analysis that errors or is stopped keeps the workspace it
    /// adopted, with the journal of the runs before it; one that finishes
    /// leaves it to its retention, like a new analysis.
    #[test]
    fn a_resumed_analysis_keeps_its_workspace_unless_it_finishes() {
        let parent = tempfile::tempdir().unwrap();
        let (mut options, _workspace) = analysis_in(parent.path(), &[]);
        let failed: anyhow::Result<ExitStatus> = Err(anyhow::anyhow!("interrupted"));
        let finished: anyhow::Result<ExitStatus> = Ok(ExitStatus::SUCCESS);
        assert_eq!(options.keep_workspace_because(&failed), None);
        options.resume = Some(parent.path().to_path_buf());
        assert!(
            options
                .keep_workspace_because(&failed)
                .unwrap()
                .contains("a resumed analysis that does not finish keeps its workspace")
        );
        assert_eq!(options.keep_workspace_because(&finished), None);
        options.partial_report_written = true;
        assert!(
            options
                .keep_workspace_because(&finished)
                .unwrap()
                .contains("a budget ended the analysis")
        );
    }

    /// A prefix search that a trial budget ends, resumed through
    /// `phase0_resume`, `RunData::launch` and the journal, with a trial runner
    /// in place of the guest: the resumed search answers the trials the first
    /// invocation ran from the journal, runs only the others, and decides
    /// what an uninterrupted search decides.
    #[test]
    fn a_prefix_search_resumed_through_the_journal_decides_as_an_uninterrupted_one() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use crate::app::analyze::rundata::TrialRunner;
        let (len, deciding) = (600, 437);
        let target = PreemptionRecord::from_sched_events(
            (0..len)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        // A trial meets the target when its prefix holds the deciding event.
        let runner = |count: Arc<AtomicUsize>| {
            TrialRunner(Some(Arc::new(move |run: &mut RunData| {
                count.fetch_add(1, Ordering::SeqCst);
                let replayed = run
                    .runopts
                    .det_opts
                    .det_config
                    .replay_schedule_from
                    .clone()
                    .unwrap();
                let prefix = PreemptionReader::new(&replayed)
                    .load_all()
                    .schedevents()
                    .len();
                run.finish_for_test(prefix > deciding, std::time::Duration::from_secs(1));
                Ok(())
            })))
        };
        let search = ["--target-stdout=FAILED", "--prefix-search"];

        let parent = tempfile::tempdir().unwrap();
        let uninterrupted_runs = Arc::new(AtomicUsize::new(0));
        let (mut uninterrupted, _uninterrupted_workspace) =
            analysis_in(&parent.path().join("uninterrupted"), &search);
        uninterrupted.start_checkpoint().unwrap();
        uninterrupted.trial_runner = runner(uninterrupted_runs.clone());
        let expected = uninterrupted.phase5_prefix_search(&target).unwrap();
        let all = uninterrupted_runs.load(Ordering::SeqCst);
        assert!(all > 4, "{all} trials");

        let stopped_runs = Arc::new(AtomicUsize::new(0));
        let mut first_args = search.to_vec();
        first_args.push("--trial-budget=4");
        let (mut first, mut workspace) = analysis_in(&parent.path().join("first"), &first_args);
        workspace.keep("the resumed analysis owns it");
        first.start_checkpoint().unwrap();
        first.budget = Budget::new(first.time_budget, first.trial_budget);
        first.trial_runner = runner(stopped_runs.clone());
        let Err(error) = first.phase5_prefix_search(&target) else {
            panic!("the trial budget did not end the search");
        };
        assert!(error.downcast_ref::<BudgetExpired>().is_some(), "{error:#}");
        assert_eq!(stopped_runs.load(Ordering::SeqCst), 4);

        let path = workspace.path().to_path_buf();
        let resume = format!("--resume={}", path.display());
        let mut argv = vec!["analyze", resume.as_str()];
        argv.extend(search);
        argv.extend(["--", "--chaos", "/bin/true"]);
        let mut resumed = AnalyzeOpts::try_parse_from(argv).unwrap();
        let resumed_workspace = resumed.phase0_resume(&path).unwrap();
        let resumed_runs = Arc::new(AtomicUsize::new(0));
        resumed.trial_runner = runner(resumed_runs.clone());
        let decided = resumed.phase5_prefix_search(&target).unwrap();
        assert_eq!(decided.decision, expected.decision);
        assert_eq!(decided.decision, deciding);
        assert_eq!(resumed.journal.answered(), 4);
        assert_eq!(resumed_runs.load(Ordering::SeqCst), all - 4);
        drop(resumed_workspace);
        drop(workspace);
    }

    /// A resumed search takes a journaled trial's outcome only with the run
    /// summary it was journaled with. A trial that left its prefix, whose
    /// summary was since replaced with one that shows no departure, runs
    /// again, and the search refuses at the departure the trial makes.
    #[test]
    fn a_resumed_search_reruns_a_trial_whose_summary_was_replaced() {
        use std::sync::Arc;
        use std::sync::Mutex;

        use detcore_model::summary::DesyncKind;
        use detcore_model::summary::DesyncNote;
        use detcore_model::summary::RunSummary;

        use crate::app::analyze::rundata::TrialRunner;
        let (len, deciding) = (200, 137);
        let target = PreemptionRecord::from_sched_events(
            (0..len)
                .map(|i| SchedEvent::branches(DetTid::from_raw(3 + (i % 2)), 1))
                .collect(),
        );
        // The first trial whose prefix holds record event #26 leaves it there,
        // and that prefix's trial leaves it whenever it runs; every other
        // trial follows its prefix.
        let departing: Arc<Mutex<Option<(usize, PathBuf)>>> = Arc::new(Mutex::new(None));
        let runner = |ran: Arc<Mutex<Vec<usize>>>| {
            let departing = departing.clone();
            TrialRunner(Some(Arc::new(move |run: &mut RunData| {
                let replayed = run
                    .runopts
                    .det_opts
                    .det_config
                    .replay_schedule_from
                    .clone()
                    .unwrap();
                let prefix = PreemptionReader::new(&replayed)
                    .load_all()
                    .schedevents()
                    .len();
                ran.lock().unwrap().push(prefix);
                std::fs::copy(&replayed, run.sched_path_out()).unwrap();
                run.finish_for_test(prefix > deciding, std::time::Duration::from_secs(1));
                let path = run.runopts.summary_json.clone().unwrap();
                let departs = {
                    let mut chosen = departing.lock().unwrap();
                    if chosen.is_none() && prefix > 26 {
                        *chosen = Some((prefix, path.clone()));
                    }
                    chosen.as_ref().is_some_and(|(at, _)| *at == prefix)
                };
                if departs {
                    let summary = RunSummary {
                        schedevent_desynced: 1,
                        desync_notes: vec![DesyncNote {
                            kind: DesyncKind::ScheduleEvent,
                            thread: Some(DetTid::from_raw(4)),
                            record_event: Some(26),
                            checkpoints: Vec::new(),
                            background_starts: Vec::new(),
                            reported_at: None,
                            message: "DESYNC first schedule event 26".to_owned(),
                        }],
                        ..Default::default()
                    };
                    std::fs::write(&path, serde_json::to_vec(&summary).unwrap()).unwrap();
                }
                Ok(())
            })))
        };
        let search = ["--target-stdout=FAILED", "--prefix-search"];

        let parent = tempfile::tempdir().unwrap();
        let (mut first, mut workspace) = analysis_in(&parent.path().join("first"), &search);
        workspace.keep("the resumed analysis owns it");
        first.start_checkpoint().unwrap();
        first.trial_runner = runner(Arc::new(Mutex::new(Vec::new())));
        let Err(error) = first.phase5_prefix_search(&target) else {
            panic!("the first search took the outcome of a trial that left its prefix");
        };
        assert!(
            format!("{error:#}")
                .contains("left them at record event #26 (ScheduleEvent, thread 4)"),
            "{error:#}"
        );
        let (prefix, summary) = departing.lock().unwrap().clone().unwrap();
        // The departed trial's summary, replaced with one of no departure.
        std::fs::write(
            &summary,
            serde_json::to_vec(&RunSummary::default()).unwrap(),
        )
        .unwrap();

        let path = workspace.path().to_path_buf();
        let resume = format!("--resume={}", path.display());
        let mut argv = vec!["analyze", resume.as_str()];
        argv.extend(search);
        argv.extend(["--", "--chaos", "/bin/true"]);
        let mut resumed = AnalyzeOpts::try_parse_from(argv).unwrap();
        let resumed_workspace = resumed.phase0_resume(&path).unwrap();
        let resumed_ran = Arc::new(Mutex::new(Vec::new()));
        resumed.trial_runner = runner(resumed_ran.clone());
        let Err(error) = resumed.phase5_prefix_search(&target) else {
            panic!("the resumed search took a cached outcome whose summary was replaced");
        };
        assert!(
            matches!(
                error.downcast_ref::<AnalyzeFailure>(),
                Some(AnalyzeFailure::ReplayNotReproducible(_))
            ),
            "{error:#}"
        );
        assert!(
            format!("{error:#}")
                .contains("left them at record event #26 (ScheduleEvent, thread 4)"),
            "{error:#}"
        );
        let resumed_ran = resumed_ran.lock().unwrap().clone();
        assert!(
            resumed_ran.contains(&prefix),
            "the resumed search did not run prefix {prefix} again: {resumed_ran:?}"
        );
        drop(resumed_workspace);
        drop(workspace);
    }
}

#[cfg(test)]
mod replay_departure_tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn marked_target_evidence_cannot_pass_selfcheck_or_become_an_endpoint() {
        let directory = tempfile::tempdir().unwrap();
        let mut options = AnalyzeOpts::try_parse_from(["analyze", "--", "/bin/true"]).unwrap();
        options.tmp_dir = Some(directory.path().to_path_buf());
        for marker in [None, Some(7)] {
            let record = PreemptionRecord::from_sched_events(vec![SchedEvent::branches(
                detcore::types::DetTid::from_raw(3),
                1,
            )])
            .retain_replay_departure(marker);
            let path = directory.path().join("target.json");
            record.write_to_disk(&path).unwrap();
            let runopts = crate::app::run::RunOpts::try_parse_from(["run", "/bin/true"]).unwrap();
            let make_run = || {
                RunData::from_minimize_output(
                    &options,
                    "target".into(),
                    runopts.clone(),
                    record.clone(),
                    path.clone(),
                    directory.path().join("target.log"),
                )
            };
            // A marked input must stop even before the optional selfcheck
            // launches; the ordinary no-selfcheck endpoint remains accepted.
            let mut run = make_run();
            let mut check = options.clone();
            check.selfcheck = marker.is_some();
            let checked = check.phase3_strict_preempt_replay_check(
                &GlobalOpts::try_parse_from(["hermit"]).unwrap(),
                &mut run,
            );
            let projected = run
                .require_complete_output()
                .map(|()| run.preempts_out().schedevents().clone());
            let promoted = options.clone().save_final_target_sched_events(make_run());
            if marker.is_some() {
                for error in [
                    checked.unwrap_err(),
                    projected.unwrap_err(),
                    promoted.err().expect("marked target was promoted"),
                ] {
                    assert!(
                        error
                            .downcast_ref::<crate::app::container::PolicyRefusal>()
                            .is_some(),
                        "{error:#}"
                    );
                    assert!(format!("{error:#}").contains("HERMIT_INCOMPLETE_REPLAY_RECORD"));
                }
            } else {
                checked.unwrap();
                assert_eq!(projected.unwrap(), record.schedevents().clone());
                promoted.unwrap();
            }
        }
    }
}
