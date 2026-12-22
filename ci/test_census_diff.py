import json, os, subprocess, sys
from pathlib import Path

TOOL = Path(__file__).parent / "census-diff"

# Hermetic: the queue's real census env (HERMIT_CENSUS_BASE_*) must not
# leak into these fixture runs. census-check reads
# HERMIT_CENSUS_BASE_COMMIT as the expected base when no explicit
# --expected-base-commit is passed, so a stamped fixture header would
# be refused as stale against the candidate's real base.
for _key in [k for k in os.environ if k.startswith("HERMIT_CENSUS_")]:
    del os.environ[_key]


def _label(i, fact="xinuse-unstable", bead="dh-38lkn5", kind="host-capability", check="x86-64-v3-qualification"):
    return {"id": i, "kind": kind, "check": check, "fact": fact, "bead": bead}


def _run(tmp_path, base, cand, dropped=None, labels=None):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    b, c = root / "base", root / "cand"
    b.mkdir(parents=True); c.mkdir()
    for suite, ids in base.items():
        (b / f"{suite}.listed-ids").write_text("".join(f"{i}\n" for i in ids))
    for suite, rows in cand.items():
        (c / f"{suite}.outcomes.json").write_text(json.dumps({"outcomes": rows}))
    for suite, rows in (labels or {}).items():
        (c / f"{suite}.labels.json").write_text(json.dumps(rows))
    args = [sys.executable, str(TOOL), "--base", str(b), "--candidate", str(c)]
    if dropped is not None:
        d = tmp_path / "dropped.txt"; d.write_text(dropped); args += ["--dropped", str(d)]
    return subprocess.run(args, capture_output=True, text=True)


def _row(i, outcome="passed", reason=""):
    r = {"id": i, "outcome": outcome}
    if reason:
        r["reason"] = reason
    return r


def test_unlisted_disappearance_fails_naming_the_id(tmp_path):
    r = _run(tmp_path, {"s": ["a", "gone_test"]}, {"s": [_row("a")]})
    assert r.returncode == 1 and "gone_test" in r.stderr and "MISSING" in r.stderr


def test_skip_with_reason_passes_and_is_reported(tmp_path):
    # A reason alone no longer accepts a skip: the typed
    # host-capability label beside it is what accepts it.
    r = _run(tmp_path, {"s": ["a", "b"]},
             {"s": [_row("a"), _row("b", "skipped", "SKIP-ISSUE: dh-38lkn5: host-inapplicable: x")]},
             labels={"s": [_label("b")]})
    assert r.returncode == 0 and "skipped=1" in r.stdout


def test_skip_with_forged_text_but_no_label_fails(tmp_path):
    # Printed SKIP-ISSUE text earns no label: without the typed
    # record the capability check minted, the skip fails by name.
    r = _run(tmp_path, {"s": ["a", "b"]},
             {"s": [_row("a"), _row("b", "skipped", "SKIP-ISSUE: dh-38lkn5: host-inapplicable: x")]})
    _assert_named_failure(r, "without a host-capability label record", "b")


def test_skip_with_unknown_fact_fails(tmp_path):
    r = _run(tmp_path, {"s": ["a", "b"]},
             {"s": [_row("a"), _row("b", "skipped", "SKIP-ISSUE: dh-38lkn5: host-inapplicable: x")]},
             labels={"s": [_label("b", fact="calibration")]})
    _assert_named_failure(r, "unknown label fact", "b")


def test_new_test_appears_and_passes(tmp_path):
    r = _run(tmp_path, {"s": ["a"]}, {"s": [_row("a"), _row("brand_new")]})
    assert r.returncode == 0 and "+brand_new" in r.stdout and "added=1" in r.stdout


def test_added_unknown_outcome_fails(tmp_path):
    r = _run(tmp_path, {"s": []}, {"s": [_row("x", "bogus")]})
    _assert_named_failure(r, "unknown outcome", "x")


def test_added_skipped_without_reason_fails(tmp_path):
    r = _run(tmp_path, {"s": []}, {"s": [_row("x", "skipped")]})
    _assert_named_failure(r, "without a host-capability label record", "x")


def test_candidate_only_suite_unknown_outcome_fails(tmp_path):
    r = _run(tmp_path, {"s": ["a"]},
             {"s": [_row("a")], "new": [_row("x", "bogus")]})
    _assert_named_failure(r, "unknown outcome", "x")


def _run_raw(tmp_path, base, cand_raw, report_only=False):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    b, c = root / "base", root / "cand"
    b.mkdir(parents=True); c.mkdir()
    for suite, ids in base.items():
        (b / f"{suite}.listed-ids").write_text("".join(f"{i}\n" for i in ids))
    for suite, raw in cand_raw.items():
        (c / f"{suite}.outcomes.json").write_text(raw)
    args = [sys.executable, str(TOOL), "--base", str(b), "--candidate", str(c)]
    if report_only:
        args.append("--report-only")
    return subprocess.run(args, capture_output=True, text=True)


def _assert_named_failure(r, *needles, returncode=1):
    assert r.returncode == returncode, (r.returncode, r.stdout, r.stderr)
    assert "census FAIL:" in r.stderr and "Traceback" not in r.stderr
    for needle in needles:
        assert needle in r.stderr


def test_duplicate_candidate_id_failed_then_passed_fails(tmp_path):
    r = _run(tmp_path, {"s": ["a"]},
             {"s": [_row("a", "failed"), _row("a", "passed")]})
    _assert_named_failure(r, "duplicate", "a")


def test_duplicate_candidate_id_passed_then_failed_fails(tmp_path):
    r = _run(tmp_path, {"s": ["a"]},
             {"s": [_row("a", "passed"), _row("a", "failed")]})
    _assert_named_failure(r, "duplicate", "a")


def test_duplicate_base_id_fails(tmp_path):
    r = _run(tmp_path, {"s": ["a", "a"]}, {"s": [_row("a")]})
    _assert_named_failure(r, "duplicate", "a")


def test_malformed_candidate_json_is_named_failure(tmp_path):
    r = _run_raw(tmp_path, {"s": ["a"]}, {"s": "{not json"})
    _assert_named_failure(r, "malformed", "s")


def test_missing_outcomes_key_is_named_failure(tmp_path):
    r = _run_raw(tmp_path, {"s": ["a"]}, {"s": json.dumps({"rows": []})})
    _assert_named_failure(r, "outcomes", "s")


def test_malformed_candidate_json_report_only_reports(tmp_path):
    r = _run_raw(tmp_path, {"s": ["a"]}, {"s": "{not json"}, report_only=True)
    _assert_named_failure(r, "malformed", "s", returncode=0)
    assert "report-only" in r.stderr


def test_missing_outcomes_key_report_only_reports(tmp_path):
    r = _run_raw(tmp_path, {"s": ["a"]}, {"s": json.dumps({"rows": []})},
                 report_only=True)
    _assert_named_failure(r, "outcomes", "s", returncode=0)
    assert "report-only" in r.stderr


def test_duplicate_candidate_report_only_reports(tmp_path):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    b, c = root / "base", root / "cand"
    b.mkdir(parents=True); c.mkdir()
    (b / "s.listed-ids").write_text("a\n")
    (c / "s.outcomes.json").write_text(json.dumps(
        {"outcomes": [_row("a", "failed"), _row("a", "passed")]}))
    r = subprocess.run([sys.executable, str(TOOL), "--base", str(b),
                        "--candidate", str(c), "--report-only"],
                       capture_output=True, text=True)
    _assert_named_failure(r, "duplicate", "a", returncode=0)
    assert "report-only" in r.stderr


def test_whitespace_only_skip_reason_fails(tmp_path):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    b, c = root / "base", root / "cand"
    b.mkdir(parents=True); c.mkdir()
    (b / "s.listed-ids").write_text("a\n")
    (c / "s.outcomes.json").write_text(json.dumps(
        {"outcomes": [{"id": "a", "outcome": "skipped", "reason": "   "}]}))
    r = subprocess.run([sys.executable, str(TOOL), "--base", str(b),
                        "--candidate", str(c)], capture_output=True, text=True)
    _assert_named_failure(r, "without a host-capability label record", "a")


CHECK = Path(__file__).parent / "census-check.sh"


def _check(tmp_path, base_ids, cand_ids=None, cand_outcomes=None,
           dropped=None, report_only=False, cand_labels=None):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    # Every supplied base carries the provenance stamp census-check requires.
    (root / "base.listed-ids").write_text(
        f"# census-base: commit={SHA_A} count={len(base_ids)}\n"
        + "".join(f"{i}\n" for i in base_ids))
    args = ["bash", str(CHECK), "--base-listed", str(root / "base.listed-ids")]
    if cand_outcomes is not None:
        (root / "cand.outcomes.json").write_text(
            json.dumps({"outcomes": cand_outcomes}))
        args += ["--candidate-outcomes", str(root / "cand.outcomes.json")]
        if cand_labels is not None:
            (root / "cand.labels.json").write_text(json.dumps(cand_labels))
            args += ["--candidate-labels", str(root / "cand.labels.json")]
    else:
        (root / "cand.listed-ids").write_text(
            "".join(f"{i}\n" for i in (cand_ids or [])))
        args += ["--candidate-listed", str(root / "cand.listed-ids")]
    if dropped is not None:
        (root / "dropped.txt").write_text(dropped)
        args += ["--dropped", str(root / "dropped.txt")]
    if report_only:
        args.append("--report-only")
    return subprocess.run(args, capture_output=True, text=True)


def test_wired_listed_removal_fails_naming_it(tmp_path):
    # (a)+(d): a test removed from the suite's listed population on the
    # wired census-check path fails naming it -- the failure mode the
    # deleted count pins used to catch, now with the ID.
    r = _check(tmp_path, ["pkg/bin/kept", "pkg/bin/gone_test"],
               cand_ids=["pkg/bin/kept"])
    assert r.returncode == 1 and "gone_test" in r.stderr and "MISSING" in r.stderr


def test_wired_skip_with_reason_passes_and_is_reported(tmp_path):
    # (b): skipped with its typed host-capability label passes and
    # is reported in the totals, through the wired census-check.
    r = _check(tmp_path, ["pkg/bin/a", "pkg/bin/b"],
               cand_outcomes=[_row("pkg/bin/a"),
                              _row("pkg/bin/b", "skipped", "SKIP-ISSUE: dh-38lkn5: host-inapplicable: x")],
               cand_labels=[_label("pkg/bin/b")])
    assert r.returncode == 0 and "skipped=1" in r.stdout


def test_wired_new_test_passes(tmp_path):
    # (c): a newly added test passes and is reported as an addition.
    r = _check(tmp_path, ["pkg/bin/a"],
               cand_ids=["pkg/bin/a", "pkg/bin/brand_new"])
    assert r.returncode == 0 and "+pkg/bin/brand_new" in r.stdout and "added=1" in r.stdout


def test_wired_removal_with_report_only_passes(tmp_path):
    # Enforcement is opt-out, not opt-in: the same disappearance that fails
    # by default is only a report with --report-only.
    r = _check(tmp_path, ["pkg/bin/kept", "pkg/bin/gone_test"],
               cand_ids=["pkg/bin/kept"], report_only=True)
    assert r.returncode == 0 and "gone_test" in r.stderr and "report-only" in r.stderr


def test_wired_missing_base_file_fails_closed(tmp_path):
    # A supplied-but-missing base must never degrade to "everything added".
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    (root / "cand.listed-ids").write_text("pkg/bin/a\n")
    r = subprocess.run(["bash", str(CHECK), "--base-listed", str(root / "absent.listed-ids"),
                        "--candidate-listed", str(root / "cand.listed-ids")],
                       capture_output=True, text=True)
    assert r.returncode == 2 and "absent.listed-ids" in r.stderr and "refusing" in r.stderr


def test_wired_zero_tests_fail_with_or_without_a_base(tmp_path):
    # A counted node that collects nothing is refused on every run: with no
    # base (a plain run), with a base, and when its listing is missing.
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    empty = root / "cand.listed-ids"
    empty.write_text("# a comment is not a test\n\n")
    for extra in ([], ["--base-listed", "/dev/null"]):
        r = subprocess.run(["bash", str(CHECK), "--candidate-listed", str(empty)] + extra,
                           capture_output=True, text=True)
        assert r.returncode == 2 and "zero-tests" in r.stderr, (extra, r.stderr)
    r = _check_stamped(tmp_path, ["pkg/bin/a"], [])
    assert r.returncode == 2 and "zero-tests" in r.stderr
    r = subprocess.run(["bash", str(CHECK), "--candidate-listed", str(root / "absent")],
                       capture_output=True, text=True)
    assert r.returncode == 2 and "zero-tests" in r.stderr


def test_wired_removed_base_options_are_unknown(tmp_path):
    # No run requires a base any more, so the options that required or
    # waived one are gone, and a stale caller is refused by name.
    for option in ("--require-base", "--allow-no-base"):
        r = subprocess.run(["bash", str(CHECK), "--candidate-listed", "/dev/null", option],
                           capture_output=True, text=True)
        assert r.returncode == 2 and f"unknown argument {option}" in r.stderr


def test_wired_exit_code_mapping_supplied_refusals_fail(tmp_path):
    # The exit-code contract the counted wrapper and validate rely on: no
    # base passes (0); a supplied-but-wrong base is refused (2) and a
    # vanished ID fails (1), both product failures.
    r = _check_stamped(tmp_path, ["pkg/bin/a"], ["pkg/bin/a"], commit=SHA_B)
    assert r.returncode == 2 and "census-base-stale" in r.stderr
    r = _check_stamped(tmp_path, ["pkg/bin/a", "pkg/bin/b"],
                       ["pkg/bin/a", "pkg/bin/b"], declared=3)
    assert r.returncode == 2 and "census-base-truncated" in r.stderr
    r = _check_base_dir(tmp_path, "mysuite",
                        ["pkg/bin/kept", "pkg/bin/gone_test"],
                        ["pkg/bin/kept"])
    assert r.returncode == 1 and "gone_test" in r.stderr and "MISSING" in r.stderr


SHA_A = "a" * 40
SHA_B = "b" * 40


def _check_stamped(tmp_path, base_ids, cand_ids, commit=SHA_A, declared=None,
                   expected=SHA_A, first_base=False):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    n = len(base_ids) if declared is None else declared
    marker = (f"# census-first-base: suite=mysuite base={commit} "
              f"head={SHA_B}\n" if first_base else "")
    (root / "base.listed-ids").write_text(
        f"# census-base: commit={commit} count={n}\n" + marker
        + "".join(f"{i}\n" for i in base_ids))
    (root / "cand.listed-ids").write_text("".join(f"{i}\n" for i in cand_ids))
    args = ["bash", str(CHECK), "--base-listed", str(root / "base.listed-ids"),
            "--candidate-listed", str(root / "cand.listed-ids")]
    if expected is not None:
        args += ["--expected-base-commit", expected]
    return subprocess.run(args, capture_output=True, text=True)


def test_wired_stamped_fresh_base_passes(tmp_path):
    r = _check_stamped(tmp_path, ["pkg/bin/a", "pkg/bin/b"],
                       ["pkg/bin/a", "pkg/bin/b"])
    assert r.returncode == 0, (r.returncode, r.stdout, r.stderr)


def test_wired_stale_base_commit_refused_by_name(tmp_path):
    # A base listed at the wrong commit must not pass as if current.
    r = _check_stamped(tmp_path, ["pkg/bin/a"], ["pkg/bin/a"], commit=SHA_B)
    assert r.returncode == 2 and "census-base-stale" in r.stderr
    assert SHA_B in r.stderr and SHA_A in r.stderr


def test_wired_truncated_base_refused_by_name(tmp_path):
    # Header declares 3 IDs, file holds 2: a short/truncated base.
    r = _check_stamped(tmp_path, ["pkg/bin/a", "pkg/bin/b"],
                       ["pkg/bin/a", "pkg/bin/b"], declared=3)
    assert r.returncode == 2 and "census-base-truncated" in r.stderr
    assert "count=3" in r.stderr and "holds 2" in r.stderr


def test_wired_header_only_base_refused_by_name(tmp_path):
    # Header declares 1 ID, file holds none: counting the IDs must
    # yield 0 and reach the truncated refusal, never abort early.
    r = _check_stamped(tmp_path, [], ["pkg/bin/a"], declared=1)
    assert r.returncode == 2 and "census-base-truncated" in r.stderr
    assert "count=1" in r.stderr and "holds 0" in r.stderr


def test_wired_base_without_provenance_refused(tmp_path):
    # Every supplied base must carry its provenance header: an unstamped
    # base is refused, never compared as if it were current.
    r = _check(tmp_path, ["pkg/bin/a"], cand_ids=["pkg/bin/a"])
    assert r.returncode == 0
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    (root / "base.listed-ids").write_text("pkg/bin/a\n")
    (root / "cand.listed-ids").write_text("pkg/bin/a\n")
    r2 = subprocess.run(
        ["bash", str(CHECK), "--base-listed", str(root / "base.listed-ids"),
         "--candidate-listed", str(root / "cand.listed-ids")],
        capture_output=True, text=True)
    assert r2.returncode == 2 and "census-base-provenance" in r2.stderr


def _check_base_dir(tmp_path, suite, base_ids, cand_ids, commit=SHA_A,
                    declared=None, expected=SHA_A, first_base=False):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    (root / "base-dir").mkdir(parents=True)
    n = len(base_ids) if declared is None else declared
    marker = (f"# census-first-base: suite={suite} base={commit} "
              f"head={SHA_B}\n" if first_base else "")
    (root / "base-dir" / f"{suite}.listed-ids").write_text(
        f"# census-base: commit={commit} count={n}\n" + marker
        + "".join(f"{i}\n" for i in base_ids))
    (root / "cand.listed-ids").write_text("".join(f"{i}\n" for i in cand_ids))
    args = ["bash", str(CHECK), "--base-dir", str(root / "base-dir"),
            "--suite", suite, "--candidate-listed", str(root / "cand.listed-ids")]
    if expected is not None:
        args += ["--expected-base-commit", expected]
    return subprocess.run(args, capture_output=True, text=True)


def test_wired_base_dir_fresh_base_passes(tmp_path):
    # Full-profile supply: no single file, the node's suite resolves
    # its stamped base from HERMIT_CENSUS_BASE_DIR.
    r = _check_base_dir(tmp_path, "mysuite", ["pkg/bin/a", "pkg/bin/b"],
                        ["pkg/bin/a", "pkg/bin/b"])
    assert r.returncode == 0, (r.returncode, r.stdout, r.stderr)


def test_wired_base_dir_vanished_id_fails_naming_it(tmp_path):
    r = _check_base_dir(tmp_path, "mysuite",
                        ["pkg/bin/kept", "pkg/bin/gone_test"],
                        ["pkg/bin/kept"])
    assert r.returncode == 1 and "gone_test" in r.stderr and "MISSING" in r.stderr


def test_wired_base_dir_stale_commit_refused_by_name(tmp_path):
    r = _check_base_dir(tmp_path, "mysuite", ["pkg/bin/a"], ["pkg/bin/a"],
                        commit=SHA_B)
    assert r.returncode == 2 and "census-base-stale" in r.stderr


def test_wired_base_dir_truncated_refused_by_name(tmp_path):
    r = _check_base_dir(tmp_path, "mysuite", ["pkg/bin/a", "pkg/bin/b"],
                        ["pkg/bin/a", "pkg/bin/b"], declared=3)
    assert r.returncode == 2 and "census-base-truncated" in r.stderr


def test_wired_base_dir_missing_suite_refused_by_name(tmp_path):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    (root / "base-dir").mkdir(parents=True)
    (root / "cand.listed-ids").write_text("pkg/bin/a\n")
    r = subprocess.run(
        ["bash", str(CHECK), "--base-dir", str(root / "base-dir"),
         "--suite", "nosuchsuite",
         "--candidate-listed", str(root / "cand.listed-ids")],
        capture_output=True, text=True)
    assert r.returncode == 2 and "census-base-suite-missing" in r.stderr
    assert "nosuchsuite" in r.stderr


def test_wired_first_base_empty_passes_and_is_named(tmp_path):
    # A legitimate first base is empty: every candidate ID is an addition
    # through the normal comparator, and the check names the treatment.
    r = _check_base_dir(tmp_path, "mysuite", [], ["pkg/bin/a"],
                        first_base=True)
    assert r.returncode == 0, (r.returncode, r.stdout, r.stderr)
    assert "first base recorded from candidate" in r.stderr
    assert "added=1" in r.stdout


def test_wired_first_base_nonempty_vanished_fails(tmp_path):
    # The marker explains an empty baseline; it does not exempt a marked
    # baseline carrying IDs from the disappearance check.
    r = _check_base_dir(tmp_path, "mysuite",
                        ["pkg/bin/a", "pkg/bin/gone_test"],
                        ["pkg/bin/a"], first_base=True)
    assert r.returncode == 1 and "gone_test" in r.stderr and "MISSING" in r.stderr


def test_wired_first_base_duplicate_candidate_fails(tmp_path):
    r = _check_base_dir(tmp_path, "mysuite", [],
                        ["pkg/bin/a", "pkg/bin/a"], first_base=True)
    assert r.returncode == 1 and "duplicate" in r.stderr


def test_wired_first_base_malformed_outcomes_fails(tmp_path):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    (root / "base.listed-ids").write_text(
        f"# census-base: commit={SHA_A} count=0\n"
        f"# census-first-base: suite=mysuite base={SHA_A} head={SHA_B}\n")
    (root / "cand.outcomes.json").write_text("{not json")
    r = subprocess.run(
        ["bash", str(CHECK), "--base-listed", str(root / "base.listed-ids"),
         "--candidate-outcomes", str(root / "cand.outcomes.json"),
         "--expected-base-commit", SHA_A],
        capture_output=True, text=True)
    assert r.returncode == 1 and "malformed" in r.stderr


def test_wired_case_selected_is_named_not_refused(tmp_path):
    # A case-selected candidate is a subset, not the population: the
    # check names the treatment and passes
    # with no base supplied.
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    (root / "cand.listed-ids").write_text("pkg/bin/a\n")
    r = subprocess.run(
        ["bash", str(CHECK), "--candidate-listed", str(root / "cand.listed-ids"),
         "--case-selected", "--suite", "mysuite"],
        capture_output=True, text=True)
    assert r.returncode == 0 and "case-selected" in r.stderr
    assert "mysuite" in r.stderr


def test_wired_case_selected_listing_nothing_is_refused(tmp_path):
    # A case filter that matches nothing collects zero tests: that is
    # refused like any empty collection, never passed as "not applicable",
    # with or without a base.
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    (root / "cand.listed-ids").write_text("")
    for extra in ([], ["--base-listed", str(root / "missing.listed-ids")]):
        r = subprocess.run(
            ["bash", str(CHECK), "--candidate-listed", str(root / "cand.listed-ids"),
             "--case-selected", "--suite", "mysuite", *extra],
            capture_output=True, text=True)
        assert r.returncode == 2, (extra, r.returncode, r.stderr)
        assert "zero-tests" in r.stderr and "not applicable" not in r.stderr, r.stderr


def test_provenance_header_is_not_a_base_id(tmp_path):
    # census-diff fed a stamped base directly must not diff the header.
    r = _check_stamped(tmp_path, ["a"], ["a"], expected=None)
    assert r.returncode == 0 and "added=0" in r.stdout, (
        r.returncode, r.stdout, r.stderr)


def test_wired_no_base_reports_and_passes(tmp_path):
    # A plain run has no base: it checks its own population, names the
    # comparison it did not make, and passes.
    import uuid
    root = tmp_path / uuid.uuid4().hex
    root.mkdir(parents=True)
    (root / "cand.listed-ids").write_text("pkg/bin/a\n")
    r = subprocess.run(["bash", str(CHECK), "--candidate-listed", str(root / "cand.listed-ids")],
                       capture_output=True, text=True)
    assert r.returncode == 0 and "no vanished-test comparison" in r.stderr, r.stderr


def test_declared_drop_passes_and_unreasoned_skip_fails(tmp_path):
    r = _run(tmp_path, {"s": ["a", "pkg/pkg/old"]}, {"s": [_row("a")]},
             dropped="Test-Dropped: pkg/pkg/old -- removed with its backend, #999\n")
    assert r.returncode == 0 and "omitted=1" in r.stdout
    r2 = _run(tmp_path, {"s": ["a"]}, {"s": [_row("a", "skipped")]})
    assert r2.returncode == 1 and "without a host-capability label record" in r2.stderr


# The trailer hermit a4ea58535823 landed, verbatim: the nextest filter form
# of the test, which no census ID can equal, so it dropped nothing.
FILTER_FORM_TRAILER = (
    "Test-Dropped: hermit-run::external_signal_interrupt$a_verified_cell_over_ten_seconds"
    "_fails_by_the_cell_bound -- renamed to a_verified_cell_over_its_cell_bound_fails_by"
    "_the_cell_bound (the name embedded the former 10 s bound)")


def test_nextest_filter_form_drop_record_fails_naming_it(tmp_path):
    # Every base ID has an outcome, so only the drop record itself can fail.
    r = _run(tmp_path, {"s": ["pkg/pkg/a"]}, {"s": [_row("pkg/pkg/a")]},
             dropped=FILTER_FORM_TRAILER + "\n")
    _assert_named_failure(
        r, "malformed drop record",
        "hermit-run::external_signal_interrupt$a_verified_cell_over_ten_seconds"
        "_fails_by_the_cell_bound")


def test_every_malformed_drop_record_is_named(tmp_path):
    # Each record no census ID can equal fails by name, and one bad record
    # does not hide the next. A trailer with no reason is malformed too.
    malformed = [
        "Test-Dropped: old -- bare test name",
        "Test-Dropped: pkg/old -- no binary part",
        "Test-Dropped: pkg/bin/old -- binary part is not its package's",
        "Test-Dropped: pkg//old -- empty binary part",
        "Test-Dropped: pkg/pkg::bni/name/t -- kind word not bin, example or bench",
        "Test-Dropped: pkg/pkg/ -- empty test part",
        "Test-Dropped: pkg/pkg/a$b -- dollar inside the test part",
        "Test-Dropped: pkg/pkg/two words -- whitespace inside the ID",
        "Test-Dropped: reverie-process-unittest::error::tests::to_bytes -- Buck name",
        "Test-Dropped: e2e:only|three|fields -- short e2e cell",
        "Test-Dropped: pkg/pkg/no_reason",
        "Test-Dropped: pkg/pkg/empty_reason -- ",
    ]
    r = _run(tmp_path, {"s": ["pkg/pkg/a"]}, {"s": [_row("pkg/pkg/a")]},
             dropped="".join(f"{ln}\n" for ln in malformed))
    _assert_named_failure(r, "malformed drop record")
    for ln in malformed:
        assert repr(ln.strip()) in r.stderr, (ln, r.stderr)
    assert f"census-diff: {len(malformed)} " in r.stderr, r.stderr


def test_malformed_drop_record_report_only_reports(tmp_path):
    import uuid
    root = tmp_path / uuid.uuid4().hex
    b, c = root / "base", root / "cand"
    b.mkdir(parents=True); c.mkdir()
    (b / "s.listed-ids").write_text("pkg/pkg/a\n")
    (c / "s.outcomes.json").write_text(json.dumps({"outcomes": [_row("pkg/pkg/a")]}))
    (root / "dropped.txt").write_text(FILTER_FORM_TRAILER + "\n")
    r = subprocess.run([sys.executable, str(TOOL), "--base", str(b),
                        "--candidate", str(c), "--dropped", str(root / "dropped.txt"),
                        "--report-only"], capture_output=True, text=True)
    _assert_named_failure(r, "malformed drop record", "external_signal_interrupt$",
                          returncode=0)
    assert "report-only" in r.stderr


def test_only_test_dropped_trailers_are_drop_records(tmp_path):
    # The dropped file may hold whole commit bodies (git log base..head):
    # prose containing ' -- ' is not a record and never fails the census,
    # and an unprefixed '<id> -- <reason>' line drops nothing.
    dropped = (
        "run buck test foo -- --nocapture\n"
        "pkg/pkg/unprefixed -- not a trailer, so not a drop record\n"
        "Test-Dropped: pkg/pkg/old -- removed with its backend\n"
    )
    r = _run(tmp_path, {"s": ["pkg/pkg/a", "pkg/pkg/old", "pkg/pkg/unprefixed"]},
             {"s": [_row("pkg/pkg/a")]}, dropped=dropped)
    _assert_named_failure(r, "pkg/pkg/unprefixed: MISSING")
    assert "malformed" not in r.stderr and "--nocapture" not in r.stderr, r.stderr
    assert "census-diff: 1 " in r.stderr and "omitted=1" in r.stdout, (r.stdout, r.stderr)


def test_malformed_drop_record_is_named_beside_an_input_error(tmp_path):
    # A base or candidate input error stops the comparison; the malformed
    # drop records are still named beside it, and both count as failures.
    r = _run(tmp_path, {"s": ["pkg/pkg/a", "pkg/pkg/a"]}, {"s": [_row("pkg/pkg/a")]},
             dropped=FILTER_FORM_TRAILER + "\n")
    _assert_named_failure(r, "duplicate base id", "malformed drop record",
                          "external_signal_interrupt$")
    assert "census-diff: 2 " in r.stderr, r.stderr


def test_census_form_drop_records_of_every_binary_kind_drop_their_ids(tmp_path):
    # The listed-ids writer (manifest-plan nextest_cpu::listed_identities)
    # makes <package>/<binary-id>/<test>, and nextest's binary-id is the
    # package (lib, proc-macro), <package>::<target> (integration test) or
    # <package>::<kind>/<target> (bin, example, bench). The lib, test and bin
    # IDs are real census IDs; no example or bench is in the census, so those
    # two follow the grammar. An e2e cell is the e2e census's record in the
    # same trailer stream: accepted, never one of these IDs.
    dropped_ids = [
        "detcore-model/detcore-model/access_trace::tests::an_open_note_reads_with_or_without_its_kind",
        "detcore-testutils/detcore-testutils::bootstrap_rule/each_bootstrap_value_decides_as_rustc_does_on_each_channel",
        "hermit-install/hermit-install::bin/stage-detcore-liteinst/tests::arguments_refuse_every_other_shape",
        "pkg/pkg::example/demo/tests::case",
        "pkg/pkg::bench/speed/tests::case",
    ]
    e2e = "Test-Dropped: e2e:language-runtimes/go-os-exec-output|kvm|verify|portable -- dh-mq9jsx\n"
    r = _run(tmp_path, {"s": ["pkg/pkg/kept"] + dropped_ids}, {"s": [_row("pkg/pkg/kept")]},
             dropped="".join(f"Test-Dropped: {i} -- removed on purpose\n" for i in dropped_ids) + e2e)
    assert r.returncode == 0, (r.returncode, r.stdout, r.stderr)
    assert f"omitted={len(dropped_ids)}" in r.stdout and "census FAIL" not in r.stderr


if __name__ == "__main__":
    from runner_guard import run_main
    sys.exit(run_main(__file__, globals(), "census-diff"))
