//! `test-harness run` import mode: re-publish cell rows another runner wrote.
//!
//! With `E2E_IMPORT_RESULTS=<root>` the harness executes no cell. It reads the
//! rows that a Buck run of the same plan left under
//! `<root>/<lane>/manifest_<category>/results.jsonl` (the layout
//! `ci/buck-e2e/ingest.py` writes) and emits them through the normal
//! publication path, so `results.jsonl`, JUnit, `summary.json`, the retry
//! history and the dagrun test counts are produced exactly as for an executed
//! bucket. Every selected cell must be accounted for: a cell with no row and no
//! host inapplicability this machine confirms becomes an ERROR row. That is the
//! executed-equals-plan gate for an imported run, and nothing here may relax it.
//!
//! An imported cell may not end better than the same rows would have ended in
//! an executed run:
//!
//! - Every row must describe this commit's clean source, this checkout's test
//!   source, the current timeout policy, the `/proc` level the cell's test
//!   declares, and (when the binary was stamped) a binary built from this
//!   commit. Otherwise the cell is one `import-stale` ERROR.
//! - The cell's rows, in file order, must be a history a producer writes:
//!   attempts 1, 2, ... within the shared attempt cap, nothing after a PASS,
//!   and no HOST-INAPPLICABLE row (a producer reports host inapplicability
//!   only in `summary.json`). Otherwise the cell is one `import-history`
//!   ERROR. This is checked on the whole history, before anything is dropped.
//! - The producer retries every failure; this run's retry policy decides which
//!   of those retries it would have made. History after a failed attempt (a
//!   FAIL or an ERROR) that does not earn a retry here is dropped, so that
//!   attempt is the cell's verdict.
//! - The policy is the decision an executed run applies to its own attempt
//!   (`attempt_retry_cause` in `test-harness`), applied to the imported row.
//!   For an ERROR that is the skid-overshoot retry
//!   (`skid_overshoot_only_reports`,
//!   <https://github.com/rrnewton/hermit/issues/1845>) or the host-input
//!   retry (`host_input_change_only`). Neither trusts the row's labels: each
//!   re-decides the attempt from the report bytes the row retains, which must
//!   match the row's `verification_report_sha256`, and the row must record
//!   the exit, stdout and relaxation declarations of this checkout's cell. So
//!   an imported skid-overshoot ERROR whose retained evidence decides it
//!   continues to its producer's next attempt, as an executed one would, and
//!   any other ERROR (an untyped one, a report that does not match its digest,
//!   another declaration) ends the history.
//! - A PASS counts only if the producer recorded complete evidence for the
//!   execution that passed: that row's run id in `evidence_complete_executions`
//!   in the bucket's `summary.json`. Evidence from another execution of the
//!   same cell does not count.
//! - A producer's host-inapplicable claim counts only if this machine lacks a
//!   capability the cell requires, and the row carries this machine's reason.
//! - A producer writes a HOST-INAPPLICABLE row only for a history it
//!   recorded, as a cell's only row, and the kind decides what licenses it.
//!   A host-image interpreter refusal counts only if this run was given
//!   `--record-host-image-interpreter-refusals` too; a CPU-profile host
//!   fact needs no option and no baseline, because a decided host fact is
//!   the refusing host's. Either counts only with the producer's
//!   `summary.json` claim for the cell, whose typed evidence must be a
//!   record this run would make (`check_interpreter_refusal_claim`,
//!   `check_cpu_profile_host_fact_claim`); the cell is then this run's own
//!   such row, rebuilt from that evidence. An interpreter row without the
//!   option is one `import-host-image-interpreter-refusal` ERROR, and a
//!   claim either check refuses is one `import-history` ERROR, never a
//!   HOST-INAPPLICABLE and never a pass. This run's own PASS baseline check
//!   applies to an interpreter refusal as to one it recorded itself, and
//!   `HERMIT_E2E_REQUIRE_HOST_CAPS=1` fails a CPU-profile skip here too.
//!
//! An imported row is rebound to this run before publication: its `run_id`
//! (and the run id its CPU observations are bound to) becomes this run's, and
//! the observations' outer attempt follows the row's attempt, which the ingest
//! assigned from Tpx's execution order. Its `source_tree_dirty` is set when this
//! checkout is dirty, as an executed row's would be. The rows' original run ids
//! are kept and reported.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;

use crate::runner::CELL_RESULT_SCHEMA;
use crate::runner::CellResult;
use crate::runner::CpuProfileHostFactEvidence;
use crate::runner::InterpreterRefusalEvidence;
use crate::runner::RunContext;
use crate::runner::SelectedCell;
use crate::runner::cell_timeouts;
use crate::runner::check_cpu_profile_host_fact_claim;
use crate::runner::check_interpreter_refusal_claim;
use crate::runner::cpu_profile_host_fact_row;
use crate::runner::host_image_interpreter_refusal_row;
use crate::runner::host_inapplicable_result;
use crate::runner::infrastructure_error_result;
use crate::runner::is_cpu_profile_host_fact;
use crate::runner::is_host_image_interpreter_refusal;
use crate::runner::outcome_after_retries;
use crate::runner::proc_level_mismatch;
use crate::runner::test_digest;

pub const IMPORT_RESULTS_ENV: &str = "E2E_IMPORT_RESULTS";

/// The bucket directory of `(lane, category)` below an import root.
pub fn bucket_dir(root: &Path, lane: &str, category: &str) -> PathBuf {
    root.join(lane)
        .join(format!("manifest_{}", category.replace('-', "_")))
}

/// The decisions an executed run makes for itself, applied to imported rows.
pub struct ImportPolicy<'a> {
    /// Whether this run would retry after the last row of `history` (the
    /// cell's attempts up to and including that row), by the rule an
    /// executed run applies to its own history: its retry setting, the
    /// cell's `no_retry_reason`, for an ERROR the skid-overshoot and
    /// host-input rules, which re-decide the attempt from its retained
    /// report bytes, and the history's attempt cap (the skid budget only
    /// while every attempt is skid-only). It is consulted for every FAIL
    /// and ERROR row; a PASS ends the history.
    pub earns_retry: &'a dyn Fn(&SelectedCell, &[CellResult]) -> bool,
    /// Why this machine cannot run the cell, if it cannot.
    pub host_inapplicable: &'a dyn Fn(&SelectedCell) -> Option<String>,
    /// Whether this run records a host-image interpreter refusal
    /// (`--record-host-image-interpreter-refusals`), and so may accept one a
    /// producer recorded.
    pub record_refusals: bool,
}

/// What the import root says about one selected cell, already turned into the
/// rows the harness emits: every attempt in order, or one terminal row.
#[derive(Clone, Debug)]
pub struct ImportedCell {
    pub rows: Vec<CellResult>,
    /// The checked evidence of a host-image interpreter refusal the producer
    /// recorded and this run accepted; `rows` is then that one row.
    pub refusal: Option<InterpreterRefusalEvidence>,
    /// The checked evidence of a CPU-profile host fact the producer
    /// recorded and this run accepted; `rows` is then that one row.
    pub cpu_fact: Option<CpuProfileHostFactEvidence>,
}

/// The import of one `run`: one entry per selected cell, in selection order.
pub struct ImportedRun {
    pub cells: Vec<ImportedCell>,
    /// The run ids the imported rows carried before they were rebound.
    pub source_run_ids: BTreeSet<String>,
    /// Selected cells the root had nothing for.
    pub missing: usize,
    /// Producer attempts dropped because the attempt before them would not
    /// have been retried by this run.
    pub dropped_retries: usize,
}

#[derive(Deserialize)]
struct Summary {
    #[serde(default)]
    host_inapplicable_cells: Vec<SummaryCell>,
    #[serde(default)]
    evidence_complete_executions: Vec<SummaryExecution>,
    #[serde(default)]
    host_image_interpreter_refusal_cells: Vec<RefusalClaim>,
    #[serde(default)]
    cpu_profile_host_fact_cells: Vec<CpuFactClaim>,
}

/// One entry of a producer's `cpu_profile_host_fact_cells`: a cell Hermit
/// refused before every run for the same decided host fact, always
/// recorded, with the typed evidence it decided from.
#[derive(Deserialize)]
struct CpuFactClaim {
    test: String,
    mode: String,
    backend: Option<String>,
    recorded: bool,
    evidence: CpuProfileHostFactEvidence,
}

/// One entry of a producer's `host_image_interpreter_refusal_cells`: a cell
/// whose every run its host's program interpreter refused, `recorded` when the
/// producer recorded it HOST-INAPPLICABLE, with the typed evidence it decided
/// from.
#[derive(Deserialize)]
struct RefusalClaim {
    test: String,
    mode: String,
    backend: Option<String>,
    recorded: bool,
    evidence: InterpreterRefusalEvidence,
}

#[derive(Deserialize)]
struct SummaryCell {
    test: String,
    mode: String,
    backend: Option<String>,
    reason: Option<String>,
}

/// One producer execution of a cell, named by the run id its rows carry.
#[derive(Deserialize)]
struct SummaryExecution {
    test: String,
    mode: String,
    backend: Option<String>,
    run_id: String,
}

type Key = (String, String, String, String, Option<String>);

/// Per bucket, ci/buck-e2e/ingest.py's record of each producer execution that
/// wrote no row: its attempt number and, in Tpx's and Buck's own words, why
/// (`no_row_cause`). Diagnostics only: a history with a gap is refused with or
/// without it, and the refusal quotes it.
const NO_ROW_FILE: &str = "no-row-executions.jsonl";

#[derive(Deserialize)]
struct NoRowExecution {
    test: String,
    mode: String,
    backend: Option<String>,
    attempt: u64,
    cause: String,
}

fn key(lane: &str, category: &str, test: &str, mode: &str, backend: Option<&str>) -> Key {
    (
        lane.into(),
        category.into(),
        test.into(),
        mode.into(),
        backend.map(str::to_owned),
    )
}

fn cell_key(cell: &SelectedCell) -> Key {
    key(
        &cell.test.lane,
        &cell.category,
        &cell.id.test,
        &cell.id.mode,
        cell.id.backend.as_deref(),
    )
}

fn error_row(context: &RunContext, cell: &SelectedCell, kind: &str, reason: String) -> CellResult {
    let mut row = infrastructure_error_result(context, cell, reason);
    row.error_kind = Some(kind.into());
    row
}

/// Why `row` cannot stand for `cell` in this run, if it cannot.
fn stale_reason(context: &RunContext, cell: &SelectedCell, row: &CellResult) -> Option<String> {
    if row.schema != CELL_RESULT_SCHEMA {
        return Some(format!(
            "imported row has schema {}, expected {CELL_RESULT_SCHEMA}",
            row.schema
        ));
    }
    if row.hermit_sha != context.source_sha {
        return Some(format!(
            "imported row was built from {}, this run is {}",
            row.hermit_sha, context.source_sha
        ));
    }
    if row.source_tree_dirty {
        return Some("imported row was produced from a dirty source tree".into());
    }
    if let Some(binary) = row.binary_build_sha.as_deref() {
        if binary != "unknown" && !(binary.len() >= 7 && context.source_sha.starts_with(binary)) {
            return Some(format!(
                "imported row ran a Hermit stamped {binary}, this run is {}",
                context.source_sha
            ));
        }
    }
    match test_digest(&context.root, &cell.test) {
        Ok(digest) if digest == row.test_sha256 => {}
        Ok(digest) => {
            return Some(format!(
                "imported row ran test source {}, this checkout has {digest}",
                row.test_sha256
            ));
        }
        Err(error) => {
            return Some(format!(
                "cannot digest this checkout's test source: {error}"
            ));
        }
    }
    if let Some(mismatch) = proc_level_mismatch(row, cell) {
        return Some(format!(
            "imported row is not at this cell's /proc level: {mismatch}"
        ));
    }
    match cell_timeouts(context, cell) {
        Ok(policy)
            if row.execution_cpu_timeout_seconds == Some(policy.cpu_seconds)
                && row.execution_wall_timeout_seconds == Some(policy.wall_seconds) => {}
        Ok(policy) => {
            return Some(format!(
                "imported row ran with cpu/wall timeouts {:?}/{:?}, this run's policy is {}/{}",
                row.execution_cpu_timeout_seconds,
                row.execution_wall_timeout_seconds,
                policy.cpu_seconds,
                policy.wall_seconds
            ));
        }
        Err(error) => return Some(format!("cannot resolve this cell's timeouts: {error}")),
    }
    // Validate the row against the attempt its own CPU observations are
    // bound to: a harness retry's second attempt is bound to attempt 2,
    // while a row ingest renumbered from a separate producer execution is
    // bound to that execution's attempt 1.
    let Some(observations) = &row.cpu_observations else {
        return Some("imported row has no CPU observations".into());
    };
    let bound = observations.binding.outer_attempt;
    if bound != row.attempt && bound != 1 {
        return Some(format!(
            "imported row attempt {} carries CPU observations bound to attempt {bound}",
            row.attempt
        ));
    }
    let mut as_executed = row.clone();
    as_executed.attempt = bound;
    if let Err(error) = as_executed.require_cpu_observations() {
        return Some(format!(
            "imported row's CPU observations do not belong to its own execution: {error}"
        ));
    }
    None
}

/// Why `rows`, in file order, are not a history a producer writes, if they
/// are not. The executed path's own rule decides (`outcome_after_retries`),
/// and a producer writes no HOST-INAPPLICABLE row except a recorded row
/// of either kind as a cell's only row, which `load` takes
/// before this, so here any is refused. `no_rows` names, by
/// attempt, the cause the producer recorded for each execution that wrote no
/// row; it only words the refusal and never decides it.
fn history_error(rows: &[CellResult], no_rows: Option<&BTreeMap<u64, String>>) -> Option<String> {
    if let Some(row) = rows.iter().find(|row| row.outcome == "HOST-INAPPLICABLE") {
        return Some(format!(
            "imported attempt {} is a HOST-INAPPLICABLE row; a producer reports host inapplicability only in summary.json's host_inapplicable_cells",
            row.attempt
        ));
    }
    if !crate::runner::history_past_generic_bound_is_skid_qualified(rows) {
        return Some(format!(
            "imported rows are not one producer history: {} attempt(s) past the generic bound without skid-only evidence for every attempt before the final one",
            rows.len()
        ));
    }
    outcome_after_retries(rows.iter().map(|row| (row.attempt, row.outcome.as_str())))
        .err()
        .map(|error| {
            let causes = no_rows
                .into_iter()
                .flatten()
                .map(|(attempt, cause)| format!("; attempt {attempt} wrote no row: {cause}"))
                .collect::<String>();
            format!("imported rows are not one producer history: {error}{causes}")
        })
}

/// Read the import root for `cells`. `results_path` is where this run
/// publishes; an import file that is the same file is refused, because the
/// harness appends to it.
pub fn load(
    root: &Path,
    cells: &[SelectedCell],
    context: &RunContext,
    results_path: &Path,
    policy: &ImportPolicy<'_>,
) -> Result<ImportedRun, String> {
    let wanted = cells.iter().map(cell_key).collect::<BTreeSet<_>>();
    let buckets = cells
        .iter()
        .map(|cell| (cell.test.lane.clone(), cell.category.clone()))
        .collect::<BTreeSet<_>>();
    let publish = fs::canonicalize(results_path).ok();
    let mut rows = BTreeMap::<Key, Vec<CellResult>>::new();
    let mut inapplicable = BTreeMap::<Key, String>::new();
    let mut evidence_complete = BTreeSet::<(Key, String)>::new();
    let mut refusal_claims = BTreeMap::<Key, Vec<InterpreterRefusalEvidence>>::new();
    let mut cpu_fact_claims = BTreeMap::<Key, Vec<CpuProfileHostFactEvidence>>::new();
    let mut no_rows = BTreeMap::<Key, BTreeMap<u64, String>>::new();
    for (lane, category) in &buckets {
        let dir = bucket_dir(root, lane, category);
        let results = dir.join("results.jsonl");
        if publish.is_some() && fs::canonicalize(&results).ok() == publish {
            return Err(format!(
                "{IMPORT_RESULTS_ENV} file {} is this run's own results path",
                results.display()
            ));
        }
        match fs::read_to_string(&results) {
            Ok(text) => {
                for (number, line) in text.lines().enumerate() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let row: CellResult = serde_json::from_str(line).map_err(|error| {
                        format!("{}:{}: {error}", results.display(), number + 1)
                    })?;
                    if row.lane != *lane || row.category != *category {
                        return Err(format!(
                            "{}:{}: row of {}/{} in the {lane}/{category} bucket",
                            results.display(),
                            number + 1,
                            row.lane,
                            row.category
                        ));
                    }
                    let id = key(lane, category, &row.test, &row.mode, row.backend.as_deref());
                    if wanted.contains(&id) {
                        rows.entry(id).or_default().push(row);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", results.display())),
        }
        let no_row_path = dir.join(NO_ROW_FILE);
        match fs::read_to_string(&no_row_path) {
            Ok(text) => {
                for (number, line) in text.lines().enumerate() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let entry: NoRowExecution = serde_json::from_str(line).map_err(|error| {
                        format!("{}:{}: {error}", no_row_path.display(), number + 1)
                    })?;
                    let id = key(
                        lane,
                        category,
                        &entry.test,
                        &entry.mode,
                        entry.backend.as_deref(),
                    );
                    no_rows
                        .entry(id)
                        .or_default()
                        .insert(entry.attempt, entry.cause);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", no_row_path.display())),
        }
        let summary = dir.join("summary.json");
        match fs::read(&summary) {
            Ok(bytes) => {
                let summary: Summary = serde_json::from_slice(&bytes)
                    .map_err(|error| format!("{}: {error}", summary.display()))?;
                for cell in summary.host_inapplicable_cells {
                    let id = key(
                        lane,
                        category,
                        &cell.test,
                        &cell.mode,
                        cell.backend.as_deref(),
                    );
                    if wanted.contains(&id) {
                        inapplicable.insert(id, cell.reason.unwrap_or_default());
                    }
                }
                for claim in summary.host_image_interpreter_refusal_cells {
                    if !claim.recorded {
                        continue;
                    }
                    let id = key(
                        lane,
                        category,
                        &claim.test,
                        &claim.mode,
                        claim.backend.as_deref(),
                    );
                    if wanted.contains(&id) {
                        refusal_claims.entry(id).or_default().push(claim.evidence);
                    }
                }
                for claim in summary.cpu_profile_host_fact_cells {
                    if !claim.recorded {
                        continue;
                    }
                    let id = key(
                        lane,
                        category,
                        &claim.test,
                        &claim.mode,
                        claim.backend.as_deref(),
                    );
                    if wanted.contains(&id) {
                        cpu_fact_claims.entry(id).or_default().push(claim.evidence);
                    }
                }
                evidence_complete.extend(summary.evidence_complete_executions.into_iter().map(
                    |execution| {
                        let id = key(
                            lane,
                            category,
                            &execution.test,
                            &execution.mode,
                            execution.backend.as_deref(),
                        );
                        (id, execution.run_id)
                    },
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", summary.display())),
        }
    }

    let mut source_run_ids = BTreeSet::new();
    let mut missing = 0;
    let mut dropped_retries = 0;
    let cells = cells
        .iter()
        .map(|cell| {
            let id = cell_key(cell);
            let found = rows.remove(&id);
            let claimed = inapplicable.remove(&id);
            let claims = refusal_claims.remove(&id).unwrap_or_default();
            let cpu_claims = cpu_fact_claims.remove(&id).unwrap_or_default();
            let mut refusal = None;
            let mut cpu_fact = None;
            let rows = match (found, claimed) {
                (Some(_), Some(_)) => vec![error_row(
                    context,
                    cell,
                    "import-conflict",
                    format!(
                        "{IMPORT_RESULTS_ENV} has both result rows and a host-inapplicable entry for this cell"
                    ),
                )],
                (None, Some(claimed)) => match (policy.host_inapplicable)(cell) {
                    Some(reason) => vec![host_inapplicable_result(context, cell, reason)],
                    None => vec![error_row(
                        context,
                        cell,
                        "import-host-inapplicable-unconfirmed",
                        format!(
                            "{IMPORT_RESULTS_ENV} says this cell could not run ({claimed:?}), but this machine has every capability it requires"
                        ),
                    )],
                },
                (None, None) => {
                    missing += 1;
                    vec![error_row(
                        context,
                        cell,
                        "import-missing",
                        format!(
                            "{IMPORT_RESULTS_ENV}={} has no result for this selected cell",
                            root.display()
                        ),
                    )]
                }
                (Some(found), None)
                    if found.len() == 1 && is_host_image_interpreter_refusal(&found[0]) =>
                {
                    // A producer's recorded host-image interpreter refusal.
                    let row = &found[0];
                    if let Some(reason) = stale_reason(context, cell, row) {
                        vec![error_row(context, cell, "import-stale", reason)]
                    } else if !policy.record_refusals {
                        vec![error_row(
                            context,
                            cell,
                            "import-host-image-interpreter-refusal",
                            format!(
                                "{IMPORT_RESULTS_ENV}'s producer recorded this cell as a host-image interpreter refusal, which this run records only under {}: {}",
                                crate::runner::RECORD_INTERPRETER_REFUSALS_ARG,
                                row.reason.as_deref().unwrap_or("no reason")
                            ),
                        )]
                    } else {
                        let checked = match claims.as_slice() {
                            [claim] => check_interpreter_refusal_claim(cell, claim)
                                .map(|()| claim.clone()),
                            [] => Err("its summary.json has no recorded claim for it".into()),
                            _ => Err(format!(
                                "its summary.json has {} recorded claims for it",
                                claims.len()
                            )),
                        };
                        match checked {
                            Ok(evidence) => {
                                source_run_ids.insert(row.run_id.clone());
                                let rebuilt =
                                    host_image_interpreter_refusal_row(context, cell, &evidence);
                                refusal = Some(evidence);
                                vec![rebuilt]
                            }
                            Err(error) => vec![error_row(
                                context,
                                cell,
                                "import-history",
                                format!(
                                    "{IMPORT_RESULTS_ENV}'s producer recorded this cell as a host-image interpreter refusal this run does not accept: {error}"
                                ),
                            )],
                        }
                    }
                }
                (Some(found), None)
                    if found.len() == 1 && is_cpu_profile_host_fact(&found[0]) =>
                {
                    // A producer's recorded CPU-profile host fact. No option
                    // licenses it, so the checked claim is the whole gate.
                    let row = &found[0];
                    if let Some(reason) = stale_reason(context, cell, row) {
                        vec![error_row(context, cell, "import-stale", reason)]
                    } else {
                        let checked = match cpu_claims.as_slice() {
                            [claim] => check_cpu_profile_host_fact_claim(cell, claim)
                                .map(|()| claim.clone()),
                            [] => Err("its summary.json has no recorded claim for it".into()),
                            _ => Err(format!(
                                "its summary.json has {} recorded claims for it",
                                cpu_claims.len()
                            )),
                        };
                        match checked {
                            Ok(evidence) => {
                                source_run_ids.insert(row.run_id.clone());
                                let rebuilt = cpu_profile_host_fact_row(context, cell, &evidence);
                                cpu_fact = Some(evidence);
                                vec![rebuilt]
                            }
                            Err(error) => vec![error_row(
                                context,
                                cell,
                                "import-history",
                                format!(
                                    "{IMPORT_RESULTS_ENV}'s producer recorded this cell as a CPU-profile host fact this run does not accept: {error}"
                                ),
                            )],
                        }
                    }
                }
                (Some(mut found), None) => {
                    if let Some(reason) = found.iter().find_map(|row| stale_reason(context, cell, row)) {
                        vec![error_row(context, cell, "import-stale", reason)]
                    } else if let Some(reason) = history_error(&found, no_rows.get(&id)) {
                        vec![error_row(context, cell, "import-history", reason)]
                    } else {
                        // Keep the history up to the first attempt this run
                        // would not have retried. A PASS is already the last
                        // row (`history_error`), so only a failed attempt can
                        // drop later ones. A FAIL or an ERROR continues it
                        // exactly when the policy retries it: a typed skid
                        // overshoot does, as it would had this run executed
                        // the attempt, because the policy re-decides it from
                        // the report bytes the row retains.
                        let kept = found
                            .iter()
                            .enumerate()
                            .position(|(position, row)| {
                                row.outcome == "PASS"
                                    || !(policy.earns_retry)(cell, &found[..=position])
                            })
                            .map_or(found.len(), |terminal| terminal + 1);
                        dropped_retries += found.len() - kept;
                        found.truncate(kept);
                        let last = found.last().expect("a found cell has at least one row");
                        if last.outcome == "PASS"
                            && !evidence_complete.contains(&(id.clone(), last.run_id.clone()))
                        {
                            vec![error_row(
                                context,
                                cell,
                                "import-evidence-incomplete",
                                format!(
                                    "{IMPORT_RESULTS_ENV} has a PASS for this cell from producer run {}, which has no evidence_complete_executions record",
                                    last.run_id
                                ),
                            )]
                        } else {
                            found
                                .into_iter()
                                .map(|mut row| {
                                    source_run_ids.insert(std::mem::replace(
                                        &mut row.run_id,
                                        context.run_id.clone(),
                                    ));
                                    row.source_tree_dirty |= context.source_dirty;
                                    if let Some(observations) = row.cpu_observations.as_mut() {
                                        observations.binding.run_id = context.run_id.clone();
                                        observations.binding.outer_attempt = row.attempt;
                                    }
                                    row
                                })
                                .collect()
                        }
                    }
                }
            };
            ImportedCell {
                rows,
                refusal,
                cpu_fact,
            }
        })
        .collect();
    Ok(ImportedRun {
        cells,
        source_run_ids,
        missing,
        dropped_retries,
    })
}
