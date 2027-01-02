#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

"""Scenario tests for ci/buck-e2e/cell.sh and the container choice in ci/buck-e2e/defs.bzl.

CellTest runs cell.sh against a scratch bundle whose test-harness and
ci/hermetic/run-in-pinned-root.sh are stand-ins that record how they were called and
write the outputs a harness would. It checks that a cell marked
HERMIT_E2E_CONTAINER=pinned-root runs the harness only through the wrapper, with the
bundle at /src/bundle, outputs under the /results mount and a /test workdir, and that a
missing image, a non-local route or an unknown container value are reported as an
ERROR rather than run on the host. In the container, the private bundle copy's DBT
client directory gets a link to each library the image's loader (a stand-in ldd)
resolves outside the bundle, never replacing one the bundle ships, and a library the
image lacks is an ERROR. The wrapper and the harness each get a deadline that leaves
the next one out time to stop them. A cell the harness withholds as HOST-INAPPLICABLE
is reported skipped, with the harness's reason, on a local route only; on RE, or with any
other run failure, it stays failed. A cell whose every run this host's own program
interpreter refused keeps its FAIL; one the harness recorded HOST-INAPPLICABLE (error_kind
host-image-interpreter-refusal, one row) because HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS
asked it to is reported as a withheld cell is: skipped on a local route, failed under
HERMIT_E2E_REQUIRE_HOST_CAPS=1 and off a local route. A bundle's v2-rootfs that has
neither an oci-layout nor NO-V2-ROOTFS fails the cell. Nothing here needs podman, /test
or capabilities.

A diverging verify cell's artifacts also go through ci/buck-e2e/ingest.py, as Tpx
would list them, to check that both run logs come back to this host from a cell that
ran remotely (fetched with testx) and from one that ran locally (read from buck-out).
The same round trip checks the import boundary: ingest.py refuses, from both places, every
execution whose harness output cell.sh rejected (a pass followed by a failed exit, a
malformed, contradictory or duplicated record, a skip that is not an excused FAIL, a
withheld pair beside a row) or whose completion was never published (a normalizer or
publication that failed at any point), and still accepts a pass, a guest failure, an
excused diagnostic skip, a withheld cell, a recorded interpreter refusal (its one
HOST-INAPPLICABLE row) and a cell that returned no result.

ContainerChoiceTest evaluates defs.bzl's hermit_e2e_cells over the real
ci/expected-e2e-plan.json with stand-ins for the Buck builtins and checks which cells
get the pinned-root container in hybrid and local routing. ParityRouteTest and
InGuestRouteTest evaluate the same plan for each candidate backend's route with
-c hermit_e2e.cpuid_on_re off (the default): every liteinst and in-guest-trap cell
runs locally, and each parity candidate shares its ptrace reference's route.
CpuidOnReRouteTest evaluates the same plan with that switch on.

Every test that execs defs.bzl (those classes, and one CellTest case) reads it
through defs_source(). The GitHub export, facebookexperimental/hermit, carries
defs.bzl, so these tests run everywhere, and a checkout missing it fails.

In fbsource, ci:test_buck_e2e_cell also runs this file with every file it
reads staged as resources, so a diff that regenerates the plan selects it
and a stale routing pin fails there. Under Buck the inputs come only from
that resources tree; run as a script, they're this file's own directory.
"""

from __future__ import annotations

import atexit
import contextlib
import fcntl
import importlib
import importlib.resources
import json
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from typing import Any

if __package__:
    from . import test_buck_e2e_ingest as ingest_test
else:
    ingest_test = importlib.import_module("test_buck_e2e_ingest")


def _ci_dir() -> Path:
    """The ci/ tree these tests read, at its repository paths.

    Under Buck, which runs the module in its package, the files are the
    test's resources, laid out as hermit/ci/, and are read only there:
    an absent resources tree fails rather than falling back to the
    source tree, which on a test worker holds only the test's own
    inputs. The tree stays materialized for the process, because
    cell.sh and ingest.py run as subprocesses. Run as a script, in a
    source checkout or the GitHub export, it's this file's directory.
    """
    if not __package__:
        return Path(__file__).resolve().parent
    resources = importlib.resources.files(__package__) / "hermit" / "ci"
    if not resources.is_dir():
        raise FileNotFoundError(
            f"the test's resources tree {resources} is absent: ci/BUCK "
            "stages the files these tests read there")
    stack = contextlib.ExitStack()
    atexit.register(stack.close)
    return stack.enter_context(importlib.resources.as_file(resources))


CI = _ci_dir()
CELL_SH = CI / "buck-e2e" / "cell.sh"
DEFS = CI / "buck-e2e" / "defs.bzl"
PLAN = CI / "expected-e2e-plan.json"
RE_EXCLUSIONS = CI / "buck-e2e" / "re_exclusions.json"
TEST, MODE, BACKEND = "c-programs/cpuid-probe", "verify", "dbt"
CELL = f"{TEST}/{MODE}@{BACKEND}"
SLUG = "c-programs-cpuid-probe-verify-dbt"
# The error kind and a reason of the row the harness records, under
# --record-host-image-interpreter-refusals, for a cell whose every run this host's own
# program interpreter refused (runner.rs host_image_interpreter_refusal_row).
INTERPRETER_REFUSAL = "host-image-interpreter-refusal"
INTERPRETER_REFUSAL_REASON = (
    "NOT RUN, NOT a pass, no coverage: this host's own program interpreter refused the CPU Hermit "
    "presented: \"Fatal glibc error: CPU does not support x86-64-v3\" (attempt 1); it needs "
    "x86-64-v3, above the x86-64-v2 this cell presented (qualification-refused in its run manifests)")
CPU_PROFILE_HOST_FACT = "cpu-profile-host-fact"
CPU_PROFILE_HOST_FACT_REASON = (
    "NOT RUN, NOT a pass, no coverage: this host does not qualify for the x86-64-v3 CPU profile "
    "Hermit chose, and Hermit refused every run before it started: \"XINUSE is not stable across "
    "a host FPU reload (host CPU GenuineIntel)\" (attempt 1; host CPU GenuineIntel); the decided "
    "host fact is xinuse-unstable")

# test-harness, for `run ... --results F --junit F --tpx-json F`: records its argv and
# the environment cell.sh gives it, then writes one PASS row, its test_done and the
# verify evidence a passing verify cell must return (see FAKE_VERDICT); FAKE_OUTCOME=FAIL writes a FAIL row and
# exits 1, as the harness does. HARNESS_ROOT_MAP maps a container
# path prefix to the host directory behind it, the way the fake wrapper's mounts would.
FAKE_HARNESS = r"""#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
flag = lambda name: args[args.index(name) + 1]
mapping = json.loads(os.environ.get("HARNESS_ROOT_MAP") or "{}")
def host(path):
    for prefix, target in mapping.items():
        if path == prefix or path.startswith(prefix + "/"):
            return target + path[len(prefix):]
    return path
keys = ("HERMIT_E2E_EMPTY_WORKDIR", "E2E_RESULT_ROOT", "E2E_BUILD_ROOT", "VALIDATE_RUN_STATE",
        "E2E_RUN_ID", "HERMIT_BIN", "HERMIT_INSTALL_DIR", "E2E_KEEP_VERIFY_LOGS", "E2E_PARITY_POST_PASS",
        "HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN", "HERMIT_EPOCH", "HERMIT_E2E_BUNDLE_RECORD",
        "HERMIT_E2E_DIGEST_CACHE_DIR", "HERMIT_E2E_SESSION_CENSUS", "HERMIT_E2E_SNAPSHOT_GIT",
        "HERMIT_E2E_V2_OCI_DIR", "HERMIT_E2E_V2_DIRECT",
        "HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS")
# The client directory the DBT backend would load from: name -> link target, or None.
rsrcs = os.path.join(host(os.environ.get("HERMIT_INSTALL_DIR", "/nonexistent")), "rsrcs")
links = {n: os.readlink(os.path.join(rsrcs, n)) if os.path.islink(os.path.join(rsrcs, n)) else None
         for n in sorted(os.listdir(rsrcs))} if os.path.isdir(rsrcs) else None
# With FAKE_KVM_SLOT_DIR: which KVM slot files someone holds locked while the harness runs,
# and the files behind the descriptors the harness inherited.
slots = None
if os.environ.get("FAKE_KVM_SLOT_DIR"):
    import fcntl
    slots = {}
    for n in sorted(os.listdir(os.environ["FAKE_KVM_SLOT_DIR"])):
        if not n.startswith("slot."):
            continue  # queue.lock and tickets aren't slots
        with open(os.path.join(os.environ["FAKE_KVM_SLOT_DIR"], n), "a") as f:
            try:
                fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
                slots[n] = "free"
            except BlockingIOError:
                slots[n] = "locked"
fd_targets = []
for fd in os.listdir("/proc/self/fd"):
    try:
        fd_targets.append(os.readlink("/proc/self/fd/" + fd))
    except OSError:
        pass
# The PASS baseline --record-host-image-interpreter-refusals names, as the harness reads it.
baseline = None
if "--record-host-image-interpreter-refusals" in args:
    where = host(flag("--record-host-image-interpreter-refusals"))
    baseline = sorted(os.listdir(where)) if os.path.isdir(where) else open(where).read()
with open(os.environ["FAKE_CALLS"], "a") as calls:
    calls.write(json.dumps({"who": "harness", "argv": args, "env": {k: os.environ.get(k) for k in keys},
                            "rsrcs": links, "slots": slots, "fd_targets": fd_targets,
                            "baseline": baseline}) + "\n")
# Like hermit, which writes its private verify summary into its working directory (the
# repository root when no enclosing checkout ignores `ignored/`), and a write through an
# existing bundle file, which a hard-linked copy would carry back into the bundle.
repo = host(flag("--repo-root"))
with open(os.path.join(repo, ".hermit-verify-summary-fake"), "w") as f:
    f.write("summary\n")
if os.environ.get("HERMIT_BIN", "").startswith("/src/"):
    with open(host(os.environ["HERMIT_BIN"]), "a") as f:
        f.write("written by the cell\n")
outcome = os.environ.get("FAKE_OUTCOME", "PASS")
results, tpx = host(flag("--results")), host(flag("--tpx-json"))
os.makedirs(os.path.dirname(results), exist_ok=True)
test, mode, backend = flag("--test"), flag("--mode"), flag("--backend")
# FAKE_HANG_PID_FILE: start a child, record its pid and start time there (field 22 of
# /proc/<pid>/stat, which tells it from a later process that reuses the pid), and never
# finish, like a harness whose guest hangs past the cell's deadline.
if os.environ.get("FAKE_HANG_PID_FILE"):
    import signal, subprocess, time
    # FAKE_HANG_CHILD picks the child: plain `sleep`; `ignores-term`, a `sleep` that ignores
    # SIGTERM (the shell sets the disposition and execs, so the pid and start time are the
    # sleep's); or `own-group`, a `sleep` in a process group of its own, as the real
    # harness starts every invocation (manifest-plan runner.rs, `process_group(0)`).
    # `leader-exited`: a Python process that ignores SIGTERM, starts a sleeping thread and
    # ends its main thread with pthread_exit, so its /proc/<pid>/stat reads Z while the
    # other thread still runs. `new-session`: a `sleep` that ignores SIGTERM in a session of
    # its own (setsid), out of the cell's reach by design.
    hang_child = os.environ.get("FAKE_HANG_CHILD", "")
    if hang_child == "ignores-term":
        child = subprocess.Popen(["sh", "-c", 'trap "" TERM; exec sleep 1000'])
    elif hang_child == "own-group":
        child = subprocess.Popen(["sleep", "1000"], preexec_fn=lambda: os.setpgid(0, 0))
    elif hang_child == "new-session":
        child = subprocess.Popen(["sh", "-c", 'trap "" TERM; exec sleep 1000'], start_new_session=True)
    elif hang_child == "leader-exited":
        child = subprocess.Popen([sys.executable, "-c", (
            "import ctypes, signal, threading, time\n"
            "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
            "threading.Thread(target=time.sleep, args=(1000,)).start()\n"
            "ctypes.CDLL(None).pthread_exit(None)\n")])
    else:
        child = subprocess.Popen(["sleep", "1000"])
    if hang_child in ("ignores-term", "new-session"):
        # Wait until the spawned child ignores SIGTERM (the SigIgn mask in its
        # /proc/<pid>/status), which the shell sets before it execs sleep; a pid and its start
        # time stay the same across that exec, so the recorded process is the sleep that
        # ignores SIGTERM. The wait names no executable: an image's sleep can be a multi-call
        # binary, whose /proc/<pid>/exe names that binary instead.
        term_bit = 1 << (signal.SIGTERM - 1)
        while True:
            with open(f"/proc/{child.pid}/status") as f:
                ignored = next(int(line.split()[1], 16) for line in f if line.startswith("SigIgn:"))
            if ignored & term_bit:
                break
            time.sleep(0.01)
    if hang_child == "leader-exited":
        # Wait until the main thread has exited and the other thread runs on.
        while True:
            with open(f"/proc/{child.pid}/stat") as f:
                fields = f.read().rsplit(")", 1)[1].split()
            if fields[0] == "Z" and int(fields[17]) >= 2:
                break
            time.sleep(0.01)
    with open(f"/proc/{child.pid}/stat") as f:
        started = f.read().rsplit(")", 1)[1].split()[19]
    with open(os.environ["FAKE_HANG_PID_FILE"], "w") as f:
        f.write(f"{child.pid} {started}")
    time.sleep(1000)
if outcome == "NO-RESULT":
    # Like the harness when its one cell returned no result: no row, the cell's test_done
    # failed with a null outcome, and a failed run-verdict record for the missing result.
    open(results, "w").close()
    with open(host(flag("--junit")), "w") as f:
        f.write("<testsuite/>\n")
    with open(tpx, "w") as f:
        f.write(json.dumps({"op": "test_done", "test": test + "/" + mode + "@" + backend, "status": "failed",
                            "details": json.dumps({"outcome": None, "reason": "the selected cell returned no result"})}) + "\n")
        f.write(json.dumps({"op": "test_done", "test": "test-harness/run-verdict", "status": "failed",
                            "details": json.dumps({"run_failures": ["only 0 of 1 selected cells returned a result"]})}) + "\n")
        f.write(json.dumps({"op": "all_done"}) + "\n")
    sys.exit(1)
if outcome == "HOST-INAPPLICABLE":
    # Like the harness withholding its one cell: no row, the cell's test_done skipped, and
    # a failed run-verdict record because the run executed nothing. FAKE_RUN_FAILURES adds
    # further run failures; FAKE_RUN_FAILURES_ONLY replaces them all. FAKE_WITHHELD_TEST,
    # FAKE_WITHHELD_STATUS and FAKE_WITHHELD_OUTCOME change the withheld record,
    # FAKE_RUN_VERDICT_STATUS the run-verdict record's status, and FAKE_WITHHELD_ROW adds
    # FAKE_WITHHELD_ROW_COUNT (default 1) rows with that outcome, which a withheld cell
    # never writes, of error kind FAKE_WITHHELD_ROW_KIND. FAKE_WITHHELD_ERROR_KIND gives the
    # record an error kind and FAKE_WITHHELD_REASON replaces its reason; FAKE_EXIT replaces
    # the exit status. With the error kind host-image-interpreter-refusal on the record and
    # on one HOST-INAPPLICABLE row, it is the harness that recorded a cell whose every run
    # this host's own program interpreter refused (--record-host-image-interpreter-refusals):
    # summary.json names it, recorded, and the attempt's FAIL row is in
    # host-image-interpreter-refusals.jsonl, not in results.jsonl.
    error_kind = os.environ.get("FAKE_WITHHELD_ERROR_KIND")
    reason = os.environ.get("FAKE_WITHHELD_REASON",
                            "NOT RUN, NOT a pass, no coverage: this machine lacks exact-branch-counter")
    with open(results, "w") as f:
        for _ in range(int(os.environ.get("FAKE_WITHHELD_ROW_COUNT", "1")) if os.environ.get("FAKE_WITHHELD_ROW") else 0):
            withheld_row = {"test": test, "mode": mode, "backend": backend,
                            "outcome": os.environ["FAKE_WITHHELD_ROW"], "attempt": 1,
                            "run_id": os.environ["E2E_RUN_ID"]}
            if os.environ.get("FAKE_WITHHELD_ROW_KIND"):
                withheld_row["error_kind"] = os.environ["FAKE_WITHHELD_ROW_KIND"]
            f.write(json.dumps(withheld_row) + "\n")
    with open(host(flag("--junit")), "w") as f:
        f.write("<testsuite/>\n")
    claim = {"test": test, "mode": mode, "backend": None if backend == "native" else backend}
    if error_kind == "cpu-profile-host-fact":
        # No opt-in and no baseline: summary.json names it, and the attempts' ERROR rows
        # are in cpu-profile-host-facts.jsonl.
        summary = {"schema": 1, "host_inapplicable_cells": [], "cpu_profile_host_facts": 1,
                   "cpu_profile_host_fact_cells": [dict(claim, reason=reason, recorded=True,
                                                        evidence={"fact": "xinuse-unstable"})]}
        with open(os.path.join(os.path.dirname(results), "cpu-profile-host-facts.jsonl"), "w") as f:
            f.write(json.dumps({"test": test, "mode": mode, "backend": backend, "outcome": "ERROR",
                                "attempt": 1, "run_id": os.environ["E2E_RUN_ID"]}) + "\n")
    elif error_kind == "host-image-interpreter-refusal":
        summary = {"schema": 1, "host_inapplicable_cells": [], "host_image_interpreter_refusals": 1,
                   "host_image_interpreter_refusal_cells": [dict(claim, reason=reason, recorded=True,
                                                                 evidence={"needs": 3})]}
        with open(os.path.join(os.path.dirname(results), "host-image-interpreter-refusals.jsonl"), "w") as f:
            f.write(json.dumps({"test": test, "mode": mode, "backend": backend, "outcome": "FAIL",
                                "attempt": 1, "run_id": os.environ["E2E_RUN_ID"]}) + "\n")
    else:
        summary = {"schema": 1, "host_inapplicable_cells": [claim]}
    with open(os.path.join(os.path.dirname(results), "summary.json"), "w") as f:
        f.write(json.dumps(summary) + "\n")
    failures = ["every one of the 1 selected cell(s) was host-inapplicable; "
                "a run that executed no cell is not a pass"]
    failures += json.loads(os.environ.get("FAKE_RUN_FAILURES") or "[]")
    if os.environ.get("FAKE_RUN_FAILURES_ONLY"):
        failures = json.loads(os.environ["FAKE_RUN_FAILURES_ONLY"])
    details = {"outcome": os.environ.get("FAKE_WITHHELD_OUTCOME", "HOST-INAPPLICABLE"), "reason": reason}
    if error_kind:
        details["error_kind"] = error_kind
    with open(tpx, "w") as f:
        f.write(json.dumps({"op": "test_done",
                            "test": os.environ.get("FAKE_WITHHELD_TEST") or test + "/" + mode + "@" + backend,
                            "status": os.environ.get("FAKE_WITHHELD_STATUS", "skipped"),
                            "details": json.dumps(details)}) + "\n")
        f.write(json.dumps({"op": "test_done", "test": "test-harness/run-verdict",
                            "status": os.environ.get("FAKE_RUN_VERDICT_STATUS", "failed"),
                            "details": json.dumps({"run_failures": failures})}) + "\n")
        f.write(json.dumps({"op": "all_done"}) + "\n")
    if "FAKE_RESULTS_RAW" in os.environ:
        with open(results, "w") as f:
            f.write(os.environ["FAKE_RESULTS_RAW"])
    sys.exit(int(os.environ.get("FAKE_EXIT", "1")))
with open(results, "w") as f:
    f.write(json.dumps({"test": test, "mode": mode, "backend": backend, "outcome": outcome,
                        "attempt": 1, "run_id": os.environ["E2E_RUN_ID"]}) + "\n")
with open(host(flag("--junit")), "w") as f:
    f.write("<testsuite/>\n")
status = "passed" if outcome == "PASS" else "failed"
celldir = os.path.join(host(os.environ["E2E_RESULT_ROOT"]), "runs", os.environ["E2E_RUN_ID"],
                       os.environ["FAKE_SLUG"])
with open(tpx, "w") as f:
    f.write(json.dumps({"op": "test_done", "test": test + "/" + mode + "@" + backend, "status": status,
                        "details": json.dumps({"outcome": outcome, "artifact_dir": celldir})}) + "\n")
logs = os.path.join(celldir, "verify-logs", "verify-1")
os.makedirs(logs, exist_ok=True)
# Like hermit --keep-logs: a matched verify keeps only run 1's (golden) log, anything else
# keeps both. FAKE_VERDICT overrides the verdict, FAKE_DETLOGS ("1", "2", "12" or "")
# which logs survive, FAKE_VERIFY_JSON=missing|garbage the verdict file itself, and
# FAKE_DETLOG_LINES how many lines each log has (default 1).
verdict = os.environ.get("FAKE_VERDICT", "matched")
verify_json = os.environ.get("FAKE_VERIFY_JSON", "")
# FAKE_RUN_ARTIFACTS=1: also each run's stdout and summary, and the verdict file's
# per-run exit status and INFO counts, as hermit writes them, for the human summary.
rich = os.environ.get("FAKE_RUN_ARTIFACTS") == "1"
if verify_json != "missing":
    with open(os.path.join(celldir, "verify-1.json"), "w") as f:
        body = {"verdict": verdict}
        if rich:
            body.update(bitwise_parity=verdict == "matched",
                        compared_log_messages={"left": 7, "right": 7 if verdict == "matched" else 8},
                        compared_outputs={"left": {"exit_code": 0, "signal": None},
                                          "right": {"exit_code": 0 if verdict == "matched" else 3, "signal": None}})
        f.write("not json\n" if verify_json == "garbage" else json.dumps(body) + "\n")
if rich:
    for n in (1, 2):
        rundir = os.path.join(celldir, "verify-runs", "1", "run%d" % n)
        os.makedirs(rundir, exist_ok=True)
        with open(os.path.join(rundir, "stdout"), "w") as f:
            f.write("".join("guest line %d\n" % i for i in range(25)))
        with open(os.path.join(rundir, "summary.json"), "w") as f:
            json.dump({"realtime_elapsed": {"secs": n, "nanos": 500000000}}, f)
for n in os.environ.get("FAKE_DETLOGS", "1" if verdict == "matched" else "12"):
    with open(os.path.join(logs, "run%s_log_detlog" % n), "w") as f:
        f.write("".join("run %s detlog line %d\n" % (n, i) for i in range(int(os.environ.get("FAKE_DETLOG_LINES", "1")))))
# FAKE_SECOND_ATTEMPT: the harness retried this cell in the same execution.
# Like the real harness (runner.rs cell_artifact_path), attempt 2 gets its
# own artifact directory, "<slug>-attempt-2", and the verify evidence inside
# it is numbered from 1 again. Attempt 1's row gets FAKE_ATTEMPT1_OUTCOME,
# its verdict file FAKE_VERDICT_1 and its logs FAKE_DETLOGS; attempt 2's
# verdict is FAKE_VERDICT_2 and its logs FAKE_DETLOGS_2.
if os.environ.get("FAKE_SECOND_ATTEMPT"):
    with open(results) as f:
        row = json.loads(f.readline())
    row["attempt"] = 2
    with open(results, "w") as f:
        f.write(json.dumps(dict(row, outcome=os.environ.get("FAKE_ATTEMPT1_OUTCOME", "FAIL"),
                                attempt=1)) + "\n")
        f.write(json.dumps(row) + "\n")
    celldir2 = celldir + "-attempt-2"
    logs2 = os.path.join(celldir2, "verify-logs", "verify-1")
    os.makedirs(logs2, exist_ok=True)
    with open(os.path.join(celldir2, "verify-1.json"), "w") as f:
        f.write(json.dumps({"verdict": os.environ.get("FAKE_VERDICT_2", verdict)}) + "\n")
    with open(os.path.join(celldir, "verify-1.json"), "w") as f:
        f.write(json.dumps({"verdict": os.environ.get("FAKE_VERDICT_1", "")}) + "\n")
    for n in os.environ.get("FAKE_DETLOGS_2", "1"):
        with open(os.path.join(logs2, "run%s_log_detlog" % n), "w") as f:
            f.write("run %s detlog line 0\n" % n)
# FAKE_REFUSAL_CLAIM=kept: the harness, without --record-host-image-interpreter-refusals,
# for a cell whose every run this host's own program interpreter refused: the cell keeps
# its row, and summary.json names it, not recorded.
if os.environ.get("FAKE_REFUSAL_CLAIM") == "kept":
    claim = {"test": test, "mode": mode, "backend": None if backend == "native" else backend}
    with open(os.path.join(os.path.dirname(results), "summary.json"), "w") as f:
        f.write(json.dumps({"schema": 1, "host_inapplicable_cells": [], "host_image_interpreter_refusals": 0,
                            "host_image_interpreter_refusal_cells": [dict(claim, recorded=False, reason="refused",
                                                                          evidence={"needs": 3})]}) + "\n")
# FAKE_TPX_RAW replaces the payload with exactly these bytes, after the row and the
# evidence are written, FAKE_RESULTS_RAW the rows; FAKE_EXIT replaces the exit status.
if "FAKE_TPX_RAW" in os.environ:
    with open(tpx, "w") as f:
        f.write(os.environ["FAKE_TPX_RAW"])
if "FAKE_RESULTS_RAW" in os.environ:
    with open(results, "w") as f:
        f.write(os.environ["FAKE_RESULTS_RAW"])
sys.exit(int(os.environ["FAKE_EXIT"]) if "FAKE_EXIT" in os.environ else 0 if outcome == "PASS" else 1)
"""

# ci/hermetic/run-in-pinned-root.sh. `--check-image` exits FAKE_IMAGE_RC. A run records
# its options, the --env values it was asked to forward, the mountpoints present in
# --src, and the largest link count of a file in the staged bundle ($HERMIT_E2E_BUNDLE)
# while the container would run, then
# runs the command after `--` with /src, /results, /validate-run-state and /bundle-lower
# mapped to --src, $E2E_RESULT_ROOT, $VALIDATE_RUN_STATE and --bundle-lower, the way
# podman would.
FAKE_WRAPPER = r"""#!/usr/bin/env python3
import json, os, subprocess, sys
args = sys.argv[1:]
calls = os.environ["FAKE_CALLS"]
if args[:1] == ["--check-image"]:
    with open(calls, "a") as f:
        f.write(json.dumps({"who": "check-image", "argv": args}) + "\n")
    rc = int(os.environ.get("FAKE_IMAGE_RC", "0"))
    if rc:
        print("run-in-pinned-root: image localhost/x@sha256:00 is not present", file=sys.stderr)
    sys.exit(rc)
split = args.index("--")
opts, command = args[:split], args[split + 1:]
src = opts[opts.index("--src") + 1]
# Like run-in-pinned-root.sh, which skips a named variable that is unset.
forwarded = {n: os.environ[n] for n in (opts[i + 1] for i, o in enumerate(opts) if o == "--env")
             if n in os.environ}
mountpoints = sorted(p for p in ("target", "agent-utils/rs/target", "agent-utils/rs/.agent-utils-locks",
                                 "agent-utils/rs/.agent-utils-snapshots") if os.path.isdir(os.path.join(src, p)))
lower = opts[opts.index("--bundle-lower") + 1] if "--bundle-lower" in opts else None
bundle_max_nlink = max(os.lstat(os.path.join(d, n)).st_nlink
                       for d, _, names in os.walk(os.environ["HERMIT_E2E_BUNDLE"]) for n in names)
with open(calls, "a") as f:
    f.write(json.dumps({"who": "wrapper", "opts": opts, "command": command, "forwarded": forwarded,
                        "mountpoints": mountpoints, "bundle_max_nlink": bundle_max_nlink}) + "\n")
mapping = {"/src": src, "/results": os.environ["E2E_RESULT_ROOT"],
           "/validate-run-state": os.environ["VALIDATE_RUN_STATE"]}
if lower is not None:
    mapping["/bundle-lower"] = lower
env = {k: v for k, v in os.environ.items() if k not in forwarded}
env.update({"E2E_RESULT_ROOT": "/results", "VALIDATE_RUN_STATE": "/validate-run-state",
            "HARNESS_ROOT_MAP": json.dumps(mapping)})
env.update({k: v for k, v in forwarded.items() if k not in ("E2E_RESULT_ROOT", "VALIDATE_RUN_STATE")})
# The command is `sh -c SCRIPT NAME /src/bundle/.../rsrcs env NAME=VALUE... timeout ...
# /src/bundle/bin/test-harness ...`: run it with the container paths among its arguments
# mapped to the host.
command = [mapping["/src"] + c[len("/src"):] if c.startswith("/src/bundle/")
           else mapping[c] if c == "/bundle-lower" else c for c in command]
sys.exit(subprocess.run(command, env=env).returncode)
"""


# ldd, for the DBT client and libdetcore_dbt.so in RSRCS: what the image's loader prints
# for them, with RSRCS where /src/bundle/hermit/install/rsrcs is, plus FAKE_LDD_EXTRA
# (a line for the client) and an exit status of FAKE_LDD_RC. Given only the client, it
# prints only the client's block.
FAKE_LDD = r"""#!/bin/sh
d=$(dirname "$1")
printf '%s:\n' "$1"
printf '\tlinux-vdso.so.1 (0x00007f68c1e4e000)\n'
printf '\tlibdrx.so => %s/dynamorio/ext/lib64/release/libdrx.so (0x0000000077000000)\n' "$d"
printf '\tlibc.so.6 => /nix/store/g-glibc-2.42/lib/libc.so.6 (0x00007f68c1200000)\n'
printf '\t/nix/store/g-glibc-2.42/lib64/ld-linux-x86-64.so.2 (0x00007f68c1e50000)\n'
printf '\tlibgcc_s.so.1 => /nix/store/x-libgcc/lib/libgcc_s.so.1 (0x00007f68c1e27000)\n'
printf '\tlibshipped.so => /nix/store/s-shipped/lib/libshipped.so (0x00007f68c1e00000)\n'
[ -z "${FAKE_LDD_EXTRA:-}" ] || printf '\t%s\n' "$FAKE_LDD_EXTRA"
[ -n "${2:-}" ] || exit "${FAKE_LDD_RC:-0}"
printf '%s:\n' "$2"
printf '\tlibc.so.6 => /nix/store/g-glibc-2.42/lib/libc.so.6 (0x00007f68c1200000)\n'
printf '\tlibm.so.6 => /nix/store/g-glibc-2.42/lib/libm.so.6 (0x00007f68c1523000)\n'
printf '\tlibgcc_s.so.1 => /nix/store/x-libgcc/lib/libgcc_s.so.1 (0x00007f68c1e27000)\n'
exit "${FAKE_LDD_RC:-0}"
"""

# timeout: records its argv, then runs the real one.
FAKE_TIMEOUT = r"""#!/usr/bin/env python3
import json, os, sys
with open(os.environ["FAKE_CALLS"], "a") as f:
    f.write(json.dumps({"who": "timeout", "argv": sys.argv[1:]}) + "\n")
os.execv("/usr/bin/timeout", ["timeout"] + sys.argv[1:])
"""

# python3, ahead of the real one (REAL_PYTHON) on PATH: FAKE_NORMALIZER=crash makes cell.sh's
# verdict normalizer (`python3 - .../tpx.jsonl ...`) die before it does anything, and
# FAKE_NORMALIZER=finish-then-crash lets it finish and then die without printing;
# FAKE_PUBLISHER does the same to the step that writes the finished copy of result.json
# (`python3 - .../result.json CANDIDATE ...`), and FAKE_SWEEP=crash to the session sweep
# (`python3 - .../harness.sid`). Anything else runs.
FAKE_PYTHON = r"""#!/bin/bash
knob=
[[ ${1:-} == - && ${2:-} == */tpx.jsonl ]] && knob=${FAKE_NORMALIZER:-}
[[ ${1:-} == - && ${2:-} == */result.json ]] && knob=${FAKE_PUBLISHER:-}
[[ ${1:-} == - && ${2:-} == */harness.sid ]] && knob=${FAKE_SWEEP:-}
case $knob in
crash) exit 3 ;;
finish-then-crash) "$REAL_PYTHON" "$@" >/dev/null; exit 3 ;;
esac
exec "$REAL_PYTHON" "$@"
"""

# mv, ahead of the real one on PATH: with FAKE_MV=fail, any move to or from a path
# containing result.json fails without moving anything.
FAKE_MV = r"""#!/bin/bash
[[ ${FAKE_MV:-} == fail && $* == *result*.json* ]] && exit 1
exec /usr/bin/mv "$@"
"""

# cell.sh's own session sweep (its python, cut out of end_harness_session), run with a test
# double. With SWEEP_EACCES_PID set, opening that process's stat through its /proc/<pid>
# directory fd always fails EACCES, as a permission or I/O error would; with SWEEP_ENOMEM_PID,
# it fails ENOMEM the first SWEEP_ENOMEM_TIMES times (every time if 0); with
# SWEEP_IGNORE_KILL_PID, the sweep's SIGKILL to that process is dropped, so it stays alive as
# a member SIGKILL cannot end would; SWEEP_SCAN_COUNT names a file that receives the number of
# times the sweep scanned /proc; with SWEEP_FORK_PIDLOG, just before the sweep's SIGKILL
# lands (the first SWEEP_FORK_TIMES times, every time if 0) the double sends the member SIGUSR1
# and waits until FORKING_MEMBER's handler has logged the child it forked; with
# SWEEP_REFUSE_KILL_PID, the sweep's SIGKILL to that process fails EPERM, and with
# SWEEP_REFUSE_THEN_END=1 the double then ends that process itself, as another killer might;
# and with SWEEP_REUSE_PID, once the sweep
# has sent its SIGKILL to that process and that process has been released, the double has the
# newest child in SWEEP_FORK_PIDLOG fork one more and shows it to the sweep at the released
# pid (/proc lists it under that pid, and opening /proc/<that pid> opens the child's own
# directory), as the kernel would once its pid counter came round; it then writes "<released
# pid> <child pid>" to SWEEP_REUSE_LOG. With SWEEP_MISS_LOG, at the start of the sweep's second
# /proc scan the double has the newest child in SWEEP_FORK_PIDLOG fork one more, ends that
# child itself and waits until it has gone (as a detaching daemon's parent exits), and leaves
# the new child out of that one scan (as a member born at a number the scan has passed); it then
# writes the new child's pid to SWEEP_MISS_LOG. The pid counter knobs plant the counter (the last
# field of /proc/loadavg) themselves, never from the real one, which is small in a fresh pid
# namespace: with SWEEP_WRAP_AT=N, the sweep's reads before the Nth read 4000000, 4000001, ...
# and from the Nth on 300, 301, ... (the counter wrapped once); with SWEEP_WRAP_ALWAYS=1, they
# read 4000000, 3999999, ..., each one below the read before it (every pair of scans sees a
# wrap, and the values stay positive); with SWEEP_LASTPID_TEXT=T, the last field reads T from the
# sweep's SWEEP_LASTPID_TEXT_AT-th read on (default 1);
# SWEEP_LASTPID_COUNT names a file that receives the number of those reads; with
# SWEEP_LASTPID_EACCES=N, opening /proc/loadavg fails EACCES from the sweep's Nth read on (1:
# every read); os.fstat of an fd on /proc/loadavg, or on a file the double plants in its place,
# reports the real /proc/loadavg's device, and with SWEEP_LOADAVG_FOREIGN=1 another device (a
# file bind-mounted over procfs's, as LXCFS does); and with SWEEP_NSPID,
# the NSpid line of /proc/self/status reads those numbers instead (a /proc of another pid
# namespace). With SWEEP_HOLD_CLOCK=1, the sweep's time.monotonic() stands still until the double
# sees the sweep's first SIGKILL (its first kill pass), and from then on runs with the real
# clock: the backstop counts from the first kill pass, so the probes, counter reads and first
# /proc scan cost it nothing however slow a loaded host makes them, and a test's window starts at
# the same point of the sweep's work every run; with SWEEP_DELAY_FIRST_SCAN_S=N, the sweep's first
# /proc scan takes N s longer (a loaded host, planted); and SWEEP_CLOCK_LOG names a file that
# receives the real seconds from that first SIGKILL to the end of the sweep (-1 if none was sent).
# Everything else the sweep does is the real thing.
SWEEP_DOUBLE = r'''
import errno, os, signal, sys, time
env = os.environ
eacces, source = env.get("SWEEP_EACCES_PID"), env["SWEEP_SOURCE"]
enomem, enomem_times = env.get("SWEEP_ENOMEM_PID"), int(env.get("SWEEP_ENOMEM_TIMES", "0"))
ignore_kill, scan_count = env.get("SWEEP_IGNORE_KILL_PID"), env.get("SWEEP_SCAN_COUNT")
fork_log, fork_times = env.get("SWEEP_FORK_PIDLOG"), int(env.get("SWEEP_FORK_TIMES", "0"))
refuse_kill, refuse_then_end = env.get("SWEEP_REFUSE_KILL_PID"), env.get("SWEEP_REFUSE_THEN_END") == "1"
reuse_pid, reuse_log = env.get("SWEEP_REUSE_PID"), env.get("SWEEP_REUSE_LOG")
miss_log, wrap_at = env.get("SWEEP_MISS_LOG"), int(env.get("SWEEP_WRAP_AT", "0"))
lastpid_count, lastpid_eacces = env.get("SWEEP_LASTPID_COUNT"), int(env.get("SWEEP_LASTPID_EACCES", "0"))
wrap_always, loadavg_foreign = env.get("SWEEP_WRAP_ALWAYS") == "1", env.get("SWEEP_LOADAVG_FOREIGN") == "1"
lastpid_text, lastpid_text_at = env.get("SWEEP_LASTPID_TEXT"), int(env.get("SWEEP_LASTPID_TEXT_AT", "1"))
WRAP_BASE = 4000000  # a planted counter value above any real one a test sees, and far from 0 for any backstop
nspid, planted_dir = env.get("SWEEP_NSPID"), os.path.dirname(source)
hold_clock, clock_log = env.get("SWEEP_HOLD_CLOCK") == "1", env.get("SWEEP_CLOCK_LOG")
delay_first_scan = float(env.get("SWEEP_DELAY_FIRST_SCAN_S", "0"))
real_open, real_scandir, real_kill, real_fstat = os.open, os.scandir, signal.pidfd_send_signal, os.fstat
real_monotonic = time.monotonic  # the double's own waits always use the real clock
clock = {"held": real_monotonic(), "since": None}  # since: the real time of the sweep's first SIGKILL
def held_monotonic():
    return clock["held"] if clock["since"] is None else clock["held"] + (real_monotonic() - clock["since"])
seen = {"enomem": 0, "scans": 0, "forks": 0, "reuse_killed": False, "reuse_tried": False, "lastpid": 0}
reuse = {}  # once planted: "pid", the released pid, and "child", the pid of the child shown there
reuse_fd = os.pidfd_open(int(reuse_pid)) if reuse_pid else None
def logged():
    try:
        with open(fork_log) as f:
            return len(f.read().split())
    except FileNotFoundError:
        return 0
def names(fd, pid):
    return bool(pid) and fd is not None and os.readlink(f"/proc/self/fd/{fd}") == f"/proc/{pid}"
class Entry:
    def __init__(self, name):
        self.name = name
def plant_reuse():
    end = real_monotonic() + 10
    while real_monotonic() < end:
        try:
            real_kill(reuse_fd, 0)
        except ProcessLookupError:
            break
        time.sleep(0.01)
    else:
        return
    with open(fork_log) as f:
        newest = int(f.read().split()[-1])
    before = logged()
    fd = os.pidfd_open(newest)
    try:
        real_kill(fd, signal.SIGUSR1)
    finally:
        os.close(fd)
    end = real_monotonic() + 5
    while logged() <= before and real_monotonic() < end:
        time.sleep(0.005)
    if logged() <= before:
        return
    with open(fork_log) as f:
        child = f.read().split()[-1]
    reuse.update(pid=reuse_pid, child=child)
    with open(reuse_log, "w") as f:
        f.write(f"{reuse_pid} {child}\n")
def plant_miss():
    with open(fork_log) as f:
        parent = int(f.read().split()[-1])
    before = logged()
    pfd = os.pidfd_open(parent)
    try:
        real_kill(pfd, signal.SIGUSR1)
        end = real_monotonic() + 5
        while logged() <= before and real_monotonic() < end:
            time.sleep(0.005)
        if logged() <= before:
            return None
        real_kill(pfd, signal.SIGKILL)
        end = real_monotonic() + 10
        while real_monotonic() < end:
            try:
                real_kill(pfd, 0)
            except ProcessLookupError:
                break
            time.sleep(0.01)
        else:
            return None
    finally:
        os.close(pfd)
    with open(fork_log) as f:
        child = f.read().split()[-1]
    with open(miss_log, "w") as f:
        f.write(f"{child}\n")
    return child
def read_fd(fd):
    chunks = []
    try:
        while chunk := os.read(fd, 4096):
            chunks.append(chunk)
    finally:
        os.close(fd)
    return b"".join(chunks).decode()
def planted_file(name, text):
    path = os.path.join(planted_dir, name)
    with open(path, "w") as f:
        f.write(text)
    return real_open(path, os.O_RDONLY)
def planted_open(path, flags, mode=0o777, *, dir_fd=None):
    if dir_fd is None and path == "/proc/loadavg":
        seen["lastpid"] += 1
        if lastpid_eacces and seen["lastpid"] >= lastpid_eacces:
            raise PermissionError(errno.EACCES, "Permission denied (planted by the test)", path)
        # The planted counter values never depend on the real counter, which is small in a fresh pid namespace.
        planted = None
        if wrap_always:
            planted = str(WRAP_BASE - (seen["lastpid"] - 1))
        elif wrap_at:
            n = seen["lastpid"]
            planted = str(WRAP_BASE + n - 1) if n < wrap_at else str(300 + n - wrap_at)
        if lastpid_text is not None and seen["lastpid"] >= lastpid_text_at:
            planted = lastpid_text
        if planted is not None:
            fields = read_fd(real_open(path, flags, mode)).split()
            fields[-1] = planted
            return planted_file(f"loadavg.{seen['lastpid']}", " ".join(fields) + "\n")
    if dir_fd is None and path == "/proc/self/status" and nspid:
        text = read_fd(real_open(path, flags, mode))
        lines = ["NSpid:\t" + "\t".join(nspid.split()) if l.startswith("NSpid:") else l for l in text.splitlines()]
        return planted_file("status", "\n".join(lines) + "\n")
    if reuse and dir_fd is None and path == f"/proc/{reuse['pid']}":
        path = f"/proc/{reuse['child']}"
    if path == "stat" and names(dir_fd, eacces):
        raise PermissionError(errno.EACCES, "Permission denied (planted by the test)", "stat")
    if path == "stat" and names(dir_fd, enomem) and (enomem_times == 0 or seen["enomem"] < enomem_times):
        seen["enomem"] += 1
        raise OSError(errno.ENOMEM, "Cannot allocate memory (planted by the test)", "stat")
    return real_open(path, flags, mode, dir_fd=dir_fd)
def counted_scandir(path="."):
    if path == "/proc":
        seen["scans"] += 1
        if seen["scans"] == 1 and delay_first_scan:
            time.sleep(delay_first_scan)
        if reuse_pid and seen["reuse_killed"] and not seen["reuse_tried"]:
            seen["reuse_tried"] = True
            plant_reuse()
        if reuse:
            return iter([e for e in real_scandir(path) if e.name != reuse["child"]] + [Entry(reuse["pid"])])
        if miss_log and seen["scans"] == 2:
            missed = plant_miss()
            if missed:
                return iter([e for e in real_scandir(path) if e.name != missed])
    return real_scandir(path)
def planted_kill(pidfd, sig, siginfo=None, flags=0):
    if sig == signal.SIGKILL and clock["since"] is None:
        clock["since"] = real_monotonic()  # the sweep's first kill pass: from here its clock runs
    if sig == signal.SIGKILL and names(pidfd, ignore_kill):
        return None
    if sig == signal.SIGKILL and fork_log and (fork_times == 0 or seen["forks"] < fork_times):
        seen["forks"] += 1
        before = logged()
        real_kill(pidfd, signal.SIGUSR1)
        end = real_monotonic() + 5
        while logged() <= before and real_monotonic() < end:
            time.sleep(0.005)
    if sig == signal.SIGKILL and names(pidfd, reuse_pid):
        seen["reuse_killed"] = True
    if sig == signal.SIGKILL and names(pidfd, refuse_kill):
        if refuse_then_end:
            real_kill(pidfd, sig)
        raise PermissionError(errno.EPERM, "Operation not permitted (planted by the test)")
    return real_kill(pidfd, sig, siginfo, flags)
def serves_loadavg(fd):
    path = os.readlink(f"/proc/self/fd/{fd}")
    return path == "/proc/loadavg" or (os.path.dirname(path) == os.path.realpath(planted_dir)
                                       and os.path.basename(path).startswith("loadavg."))
def planted_fstat(fd):
    st = real_fstat(fd)
    if serves_loadavg(fd):
        fields = list(st[:10])
        fields[2] = os.stat("/proc/loadavg").st_dev + (1 if loadavg_foreign else 0)  # st_dev
        return os.stat_result(fields)
    return st
os.open, os.scandir, signal.pidfd_send_signal, os.fstat = planted_open, counted_scandir, planted_kill, planted_fstat
if hold_clock:
    time.monotonic = held_monotonic
sys.argv = ["-"] + sys.argv[1:]
try:
    exec(compile(open(source).read(), "cell.sh session sweep", "exec"), {"__name__": "__main__"})
finally:
    if scan_count:
        with open(scan_count, "w") as f:
            f.write(f"{seen['scans']}\n")
    if clock_log:
        with open(clock_log, "w") as f:
            f.write(f"{real_monotonic() - clock['since']:.3f}\n" if clock["since"] is not None else "-1\n")
    if lastpid_count:
        with open(lastpid_count, "w") as f:
            f.write(f"{seen['lastpid']}\n")
'''

# A member for the fork tests: on SIGUSR1 it forks a child, which returns to the same sleep
# with the same handler, and logs the child's pid; it writes READY once its handler is set.
FORKING_MEMBER = r'''
import os, signal, sys, time
log, ready = sys.argv[1], sys.argv[2]
def on_usr1(signum, frame):
    child = os.fork()
    if child:
        with open(log, "a") as f:
            f.write(f"{child}\n")
signal.signal(signal.SIGUSR1, on_usr1)
open(ready, "w").close()
while True:
    time.sleep(1000)
'''

# A parent outside the member's session, for the reuse and missed-member tests: it becomes a
# child subreaper (PR_SET_CHILD_SUBREAPER), so every orphan of the session it starts is its
# child; starts FORKING_MEMBER (its source, then LOG and READY) in a session of its own; writes
# that member's pid to PIDFILE; and reaps every child as soon as it dies, until none is left, so a
# dead member's pid is released at once wherever it sits in the session.
REAPING_PARENT = r'''
import ctypes, os, sys
source, log, ready, pidfile = sys.argv[1:5]
if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) != 0:
    sys.exit(f"PR_SET_CHILD_SUBREAPER failed: errno {ctypes.get_errno()}")
member = os.fork()
if member == 0:
    os.setsid()
    os.execv(sys.executable, [sys.executable, "-c", source, log, ready])
with open(pidfile + ".part", "w") as f:
    f.write(f"{member}\n")
os.rename(pidfile + ".part", pidfile)
while True:
    try:
        os.wait()
    except ChildProcessError:
        break
'''


def proc_state(pid: int) -> tuple[str, str] | None:
    """(state, session) of /proc/<pid>, or None once it is gone."""
    try:
        fields = (PROC / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
    except (FileNotFoundError, ProcessLookupError):
        return None
    return fields[0], fields[3]


def kill_session_leftovers(pids: list[int], sid: int) -> None:
    """SIGKILL each pid that is still alive in session `sid`, through a pidfd opened before the check, so a
    reused pid is never signalled."""
    for pid in pids:
        try:
            fd = os.pidfd_open(pid)
        except OSError:
            continue
        try:
            st = proc_state(pid)
            if st is not None and st[1] == str(sid) and st[0] not in ("Z", "X"):
                signal.pidfd_send_signal(fd, signal.SIGKILL)
        except ProcessLookupError:
            pass
        finally:
            os.close(fd)


# The links the container's image libraries get in the private copy's client directory.
IMAGE_LINKS = {
    "libc.so.6": "/nix/store/g-glibc-2.42/lib/libc.so.6",
    "libm.so.6": "/nix/store/g-glibc-2.42/lib/libm.so.6",
    "ld-linux-x86-64.so.2": "/nix/store/g-glibc-2.42/lib64/ld-linux-x86-64.so.2",
    "libgcc_s.so.1": "/nix/store/x-libgcc/lib/libgcc_s.so.1",
}


def write_exe(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


# cell.sh bounds the harness with `timeout --kill-after=KILL_AFTER_S "$deadline"` on both
# routes: SIGTERM to the harness's process group at the deadline, and SIGKILL this much
# later if the harness is still alive. Both are pinned from the fake timeout's recorded
# argv: the pinned-root wrapper's and harness's by
# test_harness_deadline_leaves_the_wrapper_time_to_stop, the local route's by
# test_the_deadline_kills_the_harness_and_its_children.
KILL_AFTER_S = 10


def hung_child(pid_file: Path) -> tuple[int, str]:
    """The pid and start time the fake harness recorded under FAKE_HANG_PID_FILE."""
    pid, started = pid_file.read_text().split()
    return int(pid), started


PROC = Path("/proc")


def child_state(pid: int, started: str, proc: Path = PROC) -> str | None:
    """The scheduler state of the process `pid` that started at `started`, or None once it
    is gone or `pid` belongs to a later process. Only a missing entry means gone: any other
    error reading it (a permission or I/O error) is raised, never taken for a death.

    The start time identifies the process only within one time namespace (/proc reports
    it relative to the reader's boot time); the fake harness and this test read /proc in
    the same one, as on the local route."""
    try:
        fields = (proc / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
    except (FileNotFoundError, ProcessLookupError):
        return None
    return fields[0] if fields[19] == started else None


def child_alive(pid: int, started: str) -> bool:
    """Whether that process is still alive. A zombie (Z) or dying (X) process has died: it
    only stays in /proc until its reaper waits for it. Z means the whole process has exited
    because the fake's child (`sleep`) is single-threaded; a multithreaded process whose
    main thread exited first would show Z while its other threads still ran."""
    return child_state(pid, started) not in (None, "Z", "X")


def process_alive_counting_threads(pid: int, started: str) -> bool:
    """Whether that process still runs, by its thread count: a zombie (Z) or dead (X) leader
    with one thread has exited, but a Z leader with other live threads still runs."""
    try:
        fields = (PROC / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
    except (FileNotFoundError, ProcessLookupError):
        return False
    if fields[19] != started:
        return False
    return not (fields[0] in ("Z", "X") and int(fields[17]) <= 1)


def await_child_death(pid: int, started: str, backstop_s: float) -> str | None:
    """Polls until that process has died and returns None, or returns its state if it is
    still alive `backstop_s` seconds from now."""
    end = time.monotonic() + backstop_s
    while True:
        state = child_state(pid, started)
        if state in (None, "Z", "X"):
            return None
        if time.monotonic() >= end:
            return state
        time.sleep(0.05)


def details_json(record: dict) -> dict:
    """The JSON object a cell record's details end with; cell.sh puts a human summary
    on the lines before it."""
    return json.loads(record["details"].splitlines()[-1])


class CellTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="buck-e2e-cell-test."))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.bundle = self.tmp / "bundle"
        write_exe(self.bundle / "bin" / "test-harness", FAKE_HARNESS)
        write_exe(self.bundle / "src" / "ci" / "hermetic" / "run-in-pinned-root.sh", FAKE_WRAPPER)
        (self.bundle / "build").mkdir()
        rsrcs = self.bundle / "hermit" / "install" / "rsrcs"
        rsrcs.mkdir(parents=True)
        for lib in ("libreverie_dbt_client.so", "libdetcore_dbt.so", "libshipped.so"):
            (rsrcs / lib).write_text(lib + "\n")
        write_exe(self.tmp / "image-bin" / "ldd", FAKE_LDD)
        write_exe(self.tmp / "image-bin" / "timeout", FAKE_TIMEOUT)
        (self.bundle / "hermit" / "hermit").write_text("hermit\n")
        (self.bundle / "run-state").mkdir()
        (self.bundle / "SOURCE_SHA").write_text("a" * 40 + "\n")
        # As ci/buck-e2e/BUCK :empty-v2-rootfs builds it for a bundle that ships no v2 rootfs.
        (self.bundle / "v2-rootfs").mkdir()
        (self.bundle / "v2-rootfs" / "NO-V2-ROOTFS").write_text("This bundle ships no v2 rootfs.\n")
        (self.bundle / "mini-crypto").mkdir()
        (self.bundle / "mini-crypto" / "NO-MINI-CRYPTO").write_text("This bundle ships no mini-crypto image.\n")
        self.before = sorted(str(p.relative_to(self.bundle)) for p in self.bundle.rglob("*"))
        self.calls = self.tmp / "calls.jsonl"
        self.calls.touch()

    def run_cell(self, backend: str = BACKEND, cell_test: str = TEST, cell_mode: str = MODE,
                 **env: str) -> tuple[dict, dict | None]:
        artifacts = self.tmp / "tpx" / "artifacts"
        annotations = self.tmp / "tpx" / "annotations"
        shutil.rmtree(self.tmp / "tpx", ignore_errors=True)
        base = {
            "PATH": f"{self.tmp / 'image-bin'}:{os.environ['PATH']}",
            "HOME": str(self.tmp),
            "TEST_RESULT_ARTIFACTS_DIR": str(artifacts),
            "TEST_RESULT_ARTIFACT_ANNOTATIONS_DIR": str(annotations),
            "HERMIT_E2E_BUNDLE": str(self.bundle),
            "HERMIT_E2E_ROUTE": "local",
            # A local KVM cell flocks one of the host's shared KVM slots; without a private
            # slot directory the test waits behind every real KVM cell a concurrent validate
            # runs, and times out once all 16 slots stay held.
            "HERMIT_E2E_KVM_SLOT_DIR": str(self.tmp / "kvm-slots"),
            "HERMIT_TRACING_SLOT_DIR": str(self.tmp / "tracing-slots"),
            "FAKE_CALLS": str(self.calls),
            "FAKE_SLUG": "{}-{}-{}".format(cell_test.replace("/", "-"), cell_mode, backend),
        }
        base.update(env)
        proc = subprocess.run(["bash", str(CELL_SH), cell_test, cell_mode, backend], env=base,
                              capture_output=True, text=True, timeout=120)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        lines = [json.loads(l) for l in proc.stdout.splitlines() if l.strip()]
        self.assertEqual(lines[-1], {"op": "all_done"}, proc.stdout)
        self.assertEqual(len(lines), 2, proc.stdout)
        result = artifacts / "result.json"
        return lines[0], (json.loads(result.read_text()) if result.exists() else None)

    def run_cell_without_artifact_dirs(self) -> subprocess.CompletedProcess:
        """cell.sh with neither artifact directory set, as the stock public
        runner invokes the raw cell targets."""
        env = {
            "PATH": f"{self.tmp / 'image-bin'}:{os.environ['PATH']}",
            "HOME": str(self.tmp),
            "HERMIT_E2E_BUNDLE": str(self.bundle),
            "HERMIT_E2E_ROUTE": "local",
            "FAKE_CALLS": str(self.calls),
        }
        return subprocess.run(["bash", str(CELL_SH), TEST, MODE, BACKEND], env=env,
                              capture_output=True, text=True, timeout=120)

    def calls_by(self, who: str) -> list[dict]:
        return [c for c in map(json.loads, self.calls.read_text().splitlines()) if c["who"] == who]

    def assert_error(self, done: dict, *needles: str) -> None:
        self.assertEqual(done["status"], "failed")
        details = details_json(done)
        self.assertEqual(details["outcome"], "ERROR")
        for needle in needles:
            self.assertIn(needle, details["reason"])
        self.assertEqual(self.calls_by("harness"), [], "the harness must not run")

    def test_unset_artifact_dirs_exit_nonzero_not_a_false_pass(self) -> None:
        proc = self.run_cell_without_artifact_dirs()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        lines = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(lines[-1], {"op": "all_done"}, proc.stdout)
        self.assert_error(lines[0], "artifact dirs are not set")

    def test_pinned_root_runs_the_harness_only_through_the_wrapper(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root",
                                     HERMIT_E2E_CONTAINER_REASON="privileged lane")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        self.assertEqual(details_json(done)["outcome"], "PASS")
        self.assertEqual(len(self.calls_by("check-image")), 1)
        [wrapper] = self.calls_by("wrapper")
        opts, command = wrapper["opts"], wrapper["command"]
        self.assertIn("--src-rw", opts, "hermit writes its verify summary into /src/bundle/src")
        self.assertEqual(wrapper["mountpoints"], ["agent-utils/rs/.agent-utils-locks",
                                                  "agent-utils/rs/.agent-utils-snapshots",
                                                  "agent-utils/rs/target", "target"])
        self.assertEqual(wrapper["forwarded"]["HERMIT_E2E_EMPTY_WORKDIR"], "/test")
        for name in ("E2E_RESULT_ROOT", "VALIDATE_RUN_STATE", "E2E_RUN_ID"):
            self.assertTrue(wrapper["forwarded"].get(name), name)
        self.assertEqual(wrapper["forwarded"]["E2E_KEEP_VERIFY_LOGS"], "1")
        self.assertEqual(wrapper["forwarded"]["E2E_PARITY_POST_PASS"], "0")
        self.assertNotIn("E2E_BUILD_ROOT", wrapper["forwarded"],
                         "the wrapper would replace E2E_BUILD_ROOT with /src/target/e2e-build")
        self.assertNotIn("HERMIT_EPOCH", wrapper["forwarded"], "an unset HERMIT_EPOCH is not forwarded")
        self.assertEqual(command[:2], ["sh", "-c"])
        self.assertEqual(command[3:7], ["bundle-setup", "/bundle-lower", "/src/bundle/", BACKEND])
        self.assertEqual(opts[opts.index("--bundle-lower") + 1], str(self.bundle))
        for assignment in ("E2E_BUILD_ROOT=/src/bundle/build", "HERMIT_BIN=/src/bundle/hermit/hermit",
                           "HERMIT_INSTALL_DIR=/src/bundle/hermit/install"):
            self.assertIn(assignment, command)
        self.assertIn("/src/bundle/bin/test-harness", command)
        flag = lambda name: command[command.index(name) + 1]
        self.assertEqual(flag("--repo-root"), "/src/bundle/src")
        self.assertEqual(flag("--results"), "/results/buck-cell-out/results.jsonl")
        self.assertEqual(flag("--tpx-json"), "/results/buck-cell-out/tpx.jsonl")
        self.assertEqual((flag("--test"), flag("--mode"), flag("--backend")), (TEST, MODE, BACKEND))
        self.assertTrue(all(not c.startswith(str(self.tmp)) for c in command),
                        "the in-container command must not name host paths")
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_EMPTY_WORKDIR"], "/test")
        self.assertEqual(harness["env"]["E2E_RESULT_ROOT"], "/results")
        self.assertEqual(harness["env"]["E2E_BUILD_ROOT"], "/src/bundle/build")
        # The image's libc, libm, libgcc_s and its ld.so, from the same glibc, beside the
        # client; nothing for the vdso, a library the bundle resolves itself, or one it ships.
        expected = dict(IMAGE_LINKS, **{n: None for n in ("libreverie_dbt_client.so", "libdetcore_dbt.so",
                                                          "libshipped.so")})
        self.assertEqual(harness["rsrcs"], expected)
        self.assertEqual(result["container"], "pinned-root")
        self.assertEqual(result["container_reason"], "privileged lane")
        self.assertEqual(result["empty_workdir"], "HERMIT_E2E_EMPTY_WORKDIR=/test")
        self.assertTrue(result["evidence_complete"], result)
        self.assertEqual(result["outcome"], "PASS")
        after = sorted(str(p.relative_to(self.bundle)) for p in self.bundle.rglob("*"))
        self.assertEqual(after, self.before, "cell.sh must not write into the bundle")
        self.assertEqual((self.bundle / "hermit" / "hermit").read_text(), "hermit\n",
                         "a write in the container reached the bundle: the copy shares its inodes")
        self.assertEqual(list(self.tmp.joinpath("tpx").glob("hermit-cell.*")), [], "scratch left behind")

    def test_shared_bundle_prep_is_journaled_and_never_writes_the_bundle(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        self.assertEqual(result["bundle_mode"], "shared")
        self.assertIsInstance(result["bundle_prep_ns"], int)
        self.assertGreaterEqual(result["bundle_prep_ns"], 0)
        stderr = (self.tmp / "tpx" / "artifacts" / "harness.stderr").read_text()
        self.assertIn("CELL_BUNDLE_MODE=shared", stderr)
        self.assertIn("CELL_BUNDLE_PREP_NS=", stderr)
        self.assertEqual((self.bundle / "hermit" / "hermit").read_text(), "hermit\n")

    def test_shared_bundle_adds_no_link_to_a_bundle_file(self) -> None:
        # A guest's stat of a bundle file reports its link count, which Detcore passes
        # through for a regular file. A hard-linked copy per cell made that count
        # 1 + the cells alive at that moment, so run 1 and run 2 of one cell differed
        # (nlink=164 vs 167) as other cells started. The bundle is bound read-only
        # instead: while the container runs, every bundle file still has one link.
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root")
        self.assertEqual(done["status"], "passed", done)
        [wrapper] = self.calls_by("wrapper")
        self.assertEqual(wrapper["bundle_max_nlink"], 1, "a cell hard-linked the shared bundle")
        for path in self.bundle.rglob("*"):
            if path.is_file():
                self.assertEqual(path.stat().st_nlink, 1, path)

    def test_copy_bundle_mode_keeps_the_reflink_copy_and_journals_it(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", CELL_BUNDLE_MODE="copy")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        [wrapper] = self.calls_by("wrapper")
        self.assertEqual(wrapper["command"][3:6],
                         ["link-dbt-runtime", "/src/bundle/hermit/install/rsrcs", "env"])
        self.assertNotIn("--bundle-lower", wrapper["opts"])
        self.assertEqual(wrapper["bundle_max_nlink"], 1)
        self.assertEqual(result["bundle_mode"], "copy")
        self.assertIsInstance(result["bundle_prep_ns"], int)
        stderr = (self.tmp / "tpx" / "artifacts" / "harness.stderr").read_text()
        self.assertIn("CELL_BUNDLE_MODE=copy", stderr)
        self.assertIn("CELL_BUNDLE_PREP_NS=", stderr)
        self.assertEqual((self.bundle / "hermit" / "hermit").read_text(), "hermit\n")

    def test_unknown_bundle_mode_is_an_error_not_a_run(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", CELL_BUNDLE_MODE="bogus")
        self.assert_error(done, "CELL_BUNDLE_MODE must be copy or shared")

    def test_hermit_epoch_reaches_the_harness_in_and_out_of_the_container(self) -> None:
        # Backend parity compares a ptrace reference with its candidates only under one guest
        # epoch, so the run's HERMIT_EPOCH (defs.bzl, from validate-node) must reach every
        # cell's harness: through the wrapper's --env in the pinned root, and inherited outside it.
        epoch = "2026-10-05T11:07:23+00:00"
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", HERMIT_EPOCH=epoch)
        self.assertEqual(done["status"], "passed", done)
        [wrapper] = self.calls_by("wrapper")
        self.assertEqual(wrapper["forwarded"]["HERMIT_EPOCH"], epoch)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_EPOCH"], epoch)
        done, _ = self.run_cell(HERMIT_EPOCH=epoch)
        self.assertEqual(done["status"], "passed", done)
        self.assertEqual(len(self.calls_by("wrapper")), 1, "outside the container, no wrapper runs")
        self.assertEqual(self.calls_by("harness")[-1]["env"]["HERMIT_EPOCH"], epoch)

    def test_library_missing_from_the_image_is_an_error(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root",
                                     FAKE_LDD_EXTRA="libzstd.so.1 => not found")
        self.assertIsNotNone(result)
        self.assert_error(done, "harness rc=125")
        stderr = (self.tmp / "tpx" / "artifacts" / "harness.stderr").read_text()
        self.assertIn("the pinned-root image has no libzstd.so.1, which the DBT client needs", stderr)
        self.assertEqual(result["harness_rc"], 125)

    def test_interpreter_named_by_its_path_is_linked_by_its_name(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root",
                                FAKE_LDD_EXTRA="/lib64/ld-other.so.2 => /nix/store/o/ld-other.so.2 (0x1)")
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["rsrcs"]["ld-other.so.2"], "/nix/store/o/ld-other.so.2")

    def test_non_dbt_cell_gets_no_links_and_needs_no_client(self) -> None:
        for lib in ("libreverie_dbt_client.so", "libdetcore_dbt.so"):
            (self.bundle / "hermit" / "install" / "rsrcs" / lib).unlink()
        done, result = self.run_cell("ptrace", HERMIT_E2E_CONTAINER="pinned-root", FAKE_LDD_RC="1")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        [wrapper] = self.calls_by("wrapper")
        self.assertEqual(wrapper["command"][:2], ["sh", "-c"], wrapper["command"])
        self.assertEqual(wrapper["command"][3:7], ["bundle-setup", "/bundle-lower", "/src/bundle/", "ptrace"])
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["rsrcs"], {"libshipped.so": None})
        self.assertEqual(result["harness_rc"], 0)

    def test_ldd_failure_is_an_error(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", FAKE_LDD_RC="1")
        self.assertIsNotNone(result)
        self.assert_error(done)
        self.assertNotEqual(result["harness_rc"], 0)

    def test_harness_deadline_leaves_the_wrapper_time_to_stop(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", CELL_DEADLINE_S="100")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        # The first bounds the wrapper, the second, run in the container, the harness.
        wrapper_timeout, harness_timeout = [c["argv"] for c in self.calls_by("timeout")]
        self.assertEqual(wrapper_timeout[:1], [f"--kill-after={KILL_AFTER_S}"], wrapper_timeout)
        self.assertTrue(wrapper_timeout[2].endswith("/run-in-pinned-root.sh"), wrapper_timeout)
        outer = int(wrapper_timeout[1])
        self.assertTrue(85 <= outer <= 100, f"the wrapper may run {outer} s of a 100 s deadline")
        self.assertEqual(harness_timeout[:2], [f"--kill-after={KILL_AFTER_S}", str(outer - 15)], harness_timeout)
        self.assertTrue(harness_timeout[2].endswith("/bin/test-harness"), harness_timeout)
        self.assertEqual(result["deadline_s"], outer - 15)

    def test_pinned_root_failure_is_reported(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", FAKE_OUTCOME="FAIL")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "failed")
        self.assertEqual(details_json(done)["outcome"], "FAIL")
        self.assertEqual(result["outcome"], "FAIL")
        self.assertEqual(result["harness_rc"], 1, "the harness's own exit status must reach the result")

    def test_missing_image_is_an_error_not_a_host_run(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", FAKE_IMAGE_RC="2")
        self.assert_error(done, "pinned-root image unavailable", "infra probe")
        self.assertEqual(self.calls_by("wrapper"), [])
        # A probe failure is an explicit infra ERROR row for the cell (plus a
        # result.json with a producer completion), not a missing cell.
        self.assertIsNotNone(result)
        self.assertEqual(result["outcome"], "ERROR")
        self.assertEqual(result["harness_rc"], 2)
        self.assertEqual(result["producer_completion"]["status"], "valid")
        rows = [json.loads(l) for l in (self.tmp / "tpx" / "artifacts" / "results.jsonl").read_text().splitlines()]
        self.assertEqual([r["outcome"] for r in rows], ["ERROR"])

    def test_image_probe_timeout_is_an_infra_row_not_a_missing_cell(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", FAKE_IMAGE_RC="124")
        self.assert_error(done, "pinned-root image unavailable", "rc=124")
        self.assertIsNotNone(result)
        self.assertEqual(result["outcome"], "ERROR")
        self.assertEqual(result["harness_rc"], 124)

    def test_missing_wrapper_is_an_error(self) -> None:
        (self.bundle / "src" / "ci" / "hermetic" / "run-in-pinned-root.sh").unlink()
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root")
        self.assert_error(done, "run-in-pinned-root.sh")

    def test_pinned_root_on_re_is_an_error(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root", HERMIT_E2E_ROUTE="re")
        self.assert_error(done, "needs a local route", "'re'")
        self.assertEqual(self.calls_by("check-image"), [])

    def test_local_cell_uses_the_bound_workdir_like_an_re_cell(self) -> None:
        # Backend parity compares a local candidate (kvm) with a ptrace reference that may
        # have run on RE, where /test cannot be mounted: both must use the bound /tmp/test.
        done, result = self.run_cell(HERMIT_E2E_ROUTE="local")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertIsNone(harness["env"]["HERMIT_E2E_EMPTY_WORKDIR"], "local cells use the bound /tmp/test")
        self.assertEqual(result["empty_workdir"], "")

    def test_every_pinned_root_cell_keeps_the_test_workdir(self) -> None:
        # A cell in the pinned root keeps the container's fresh tmpfs at /test, whatever its
        # backend (a DBT cell is there only for the same reasons as any other now).
        for backend, mode in (("dbt", "verify"), ("dbt", "custom"), ("ptrace", "verify"), ("kvm", "verify")):
            with self.subTest(backend=backend, mode=mode):
                self.calls.write_text("")
                done, result = self.run_cell(backend, TEST, mode, HERMIT_E2E_CONTAINER="pinned-root",
                                             HERMIT_E2E_CONTAINER_REASON="privileged lane")
                self.assertIsNotNone(result)
                self.assertEqual(done["status"], "passed", done)
                [wrapper] = self.calls_by("wrapper")
                self.assertEqual(wrapper["forwarded"]["HERMIT_E2E_EMPTY_WORKDIR"], "/test")
                [harness] = self.calls_by("harness")
                self.assertEqual(harness["env"]["HERMIT_E2E_EMPTY_WORKDIR"], "/test")
                self.assertEqual(result["empty_workdir"], "HERMIT_E2E_EMPTY_WORKDIR=/test")

    def test_a_callers_workdir_marker_never_reaches_a_bound_cell(self) -> None:
        # A cell outside the pinned root uses the bound /tmp/test even when its caller
        # exported the pinned root's marker.
        done, _ = self.run_cell(HERMIT_E2E_ROUTE="local", HERMIT_E2E_EMPTY_WORKDIR="/test")
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertIsNone(harness["env"]["HERMIT_E2E_EMPTY_WORKDIR"])

    def test_every_cell_whose_guest_asserts_the_test_workdir_gets_it(self) -> None:
        # The guest of c-programs/environment-and-workdir asserts that it starts in a fresh
        # tmpfs at /test (tests/c/environment_and_workdir.c, check_workdir), the only test
        # source that requires /test rather than adapting to it. Whatever route and container
        # defs.bzl gives each of its cells, cell.sh must hand the harness the /test workdir.
        # 5c59c0c0 gave /test only to pinned-root cells and left the verify cell on the host.
        for routing in ("hybrid", "local"):
            cells = [t for t in evaluate_cells(routing).values()
                     if t["args"][0] == "c-programs/environment-and-workdir"]
            self.assertTrue(cells, routing)
            for target in cells:
                test, mode, backend = target["args"]
                with self.subTest(routing=routing, cell=target["name"]):
                    self.calls.write_text("")
                    done, _ = self.run_cell(backend, test, mode, **target["env"])
                    self.assertEqual(done["status"], "passed", done)
                    [harness] = self.calls_by("harness")
                    self.assertEqual(harness["env"]["HERMIT_E2E_EMPTY_WORKDIR"], "/test")

    def test_unknown_container_is_an_error(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="docker")
        self.assert_error(done, "unknown HERMIT_E2E_CONTAINER 'docker'")

    def test_no_container_runs_the_harness_on_the_host(self) -> None:
        done, result = self.run_cell(HERMIT_E2E_ROUTE="re")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        self.assertEqual(self.calls_by("check-image") + self.calls_by("wrapper"), [])
        [harness] = self.calls_by("harness")
        self.assertIsNone(harness["env"]["HERMIT_E2E_EMPTY_WORKDIR"], "RE cells use the bound /tmp/test workdir")
        self.assertEqual(harness["env"]["E2E_BUILD_ROOT"], str(self.bundle / "build"))
        self.assertEqual(harness["env"]["HERMIT_BIN"], str(self.bundle / "hermit" / "hermit"))
        self.assertEqual(result["container"], "")
        self.assertEqual(result["empty_workdir"], "")

    # An RE worker's cgroup is not writable by the test, so the harness cannot give a
    # budgeted invocation a cgroup of its own there (https://github.com/rrnewton/hermit/issues/3766).
    def test_re_cell_declares_a_run_without_cgroups(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_ROUTE="re")
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN"], "1")

    def test_local_cell_drops_a_callers_cpu_scan_marker(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN="1")
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertIsNone(harness["env"]["HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN"])

    # The bundle rule's record (bundle-record) reaches the harness wherever it runs; the
    # per-host digest cache only on the host, and a caller's values never leak in.
    def test_a_bundle_record_reaches_a_host_cell_with_the_digest_cache(self) -> None:
        (self.bundle / "BUNDLE_RECORD.json").write_text("{}\n")
        done, _ = self.run_cell(HERMIT_E2E_DIGEST_CACHE_DIR=str(self.tmp / "digests"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_BUNDLE_RECORD"], str(self.bundle / "BUNDLE_RECORD.json"))
        self.assertEqual(harness["env"]["HERMIT_E2E_DIGEST_CACHE_DIR"], str(self.tmp / "digests"))

    def test_a_host_cell_digest_cache_defaults_to_a_per_user_directory(self) -> None:
        done, _ = self.run_cell()
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_DIGEST_CACHE_DIR"], f"/tmp/hermit-e2e-digests-{os.getuid()}")
        self.assertEqual(harness["env"]["HERMIT_E2E_SESSION_CENSUS"], f"/tmp/hermit-e2e-session-census-{os.getuid()}")

    def test_a_host_cell_session_census_follows_the_callers_file(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_SESSION_CENSUS=str(self.tmp / "census"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_SESSION_CENSUS"], str(self.tmp / "census"))

    def test_a_host_cell_asks_the_git_behind_a_telemetry_wrapper_only_where_there_is_one(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_SNAPSHOT_GIT=str(self.tmp / "callers-git"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        real = "/usr/local/bin/git.meta.real"
        self.assertEqual(harness["env"]["HERMIT_E2E_SNAPSHOT_GIT"], real if os.access(real, os.X_OK) else None)

    # The bundle's v2 rootfs (an oci-dir the harness retries a loader-rejected
    # verify or chaos cell under, KVM or ptrace, issue 5476) reaches the
    # harness as HERMIT_E2E_V2_OCI_DIR, from the bundle alone: a caller's
    # value never leaks in. A bundle that ships none declares it with
    # v2-rootfs/NO-V2-ROOTFS and names none; any other v2-rootfs without an
    # oci-layout fails the cell before the harness runs, so the retry is never
    # lost without a word.
    def ship_v2_rootfs(self) -> None:
        (self.bundle / "v2-rootfs" / "NO-V2-ROOTFS").unlink()
        (self.bundle / "v2-rootfs" / "oci-layout").write_text('{"imageLayoutVersion": "1.0.0"}\n')

    def test_a_bundle_v2_rootfs_reaches_a_host_cell(self) -> None:
        self.ship_v2_rootfs()
        done, _ = self.run_cell(HERMIT_E2E_V2_OCI_DIR=str(self.tmp / "elsewhere"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_V2_OCI_DIR"], str(self.bundle / "v2-rootfs"))

    def test_a_bundle_that_declares_no_v2_rootfs_names_none(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_V2_OCI_DIR=str(self.tmp / "elsewhere"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertIsNone(harness["env"]["HERMIT_E2E_V2_OCI_DIR"])

    def test_a_v2_rootfs_without_an_oci_layout_or_the_declaration_fails_the_cell(self) -> None:
        # F3 (T2): the empty directory that used to disable the retry silently, a rootfs
        # whose oci-layout was lost, and a bundle with no v2-rootfs/ at all.
        def empty() -> None:
            (self.bundle / "v2-rootfs" / "NO-V2-ROOTFS").unlink()

        def blobs_only() -> None:
            empty()
            (self.bundle / "v2-rootfs" / "index.json").write_text("{}\n")

        def absent() -> None:
            shutil.rmtree(self.bundle / "v2-rootfs")

        for name, change in (("an empty v2-rootfs", empty), ("a v2-rootfs without its oci-layout", blobs_only),
                             ("no v2-rootfs", absent)):
            with self.subTest(name):
                self.setUp()
                change()
                for route in ("local", "re"):
                    for container in ("", "pinned-root") if route == "local" else ("",):
                        done, result = self.run_cell(HERMIT_E2E_ROUTE=route, HERMIT_E2E_CONTAINER=container)
                        self.assertEqual(done["status"], "failed", done)
                        self.assertEqual(json.loads(done["details"]), {
                            "outcome": "ERROR",
                            "reason": "the bundle's v2-rootfs/ holds no oci-layout (issue 5476's v2 rootfs) and no "
                                      "NO-V2-ROOTFS (a bundle that ships none, ci/buck-e2e/BUCK :empty-v2-rootfs), so "
                                      "a loader-rejected cell would lose its v2 retry without a word"})
                        self.assertIsNone(result)
                        self.assertEqual(self.calls_by("harness"), [])

    def test_a_v2_rootfs_that_both_ships_and_declares_none_fails_the_cell(self) -> None:
        (self.bundle / "v2-rootfs" / "oci-layout").write_text('{"imageLayoutVersion": "1.0.0"}\n')
        done, result = self.run_cell()
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("holds both an oci-layout and NO-V2-ROOTFS", details_json(done)["reason"])
        self.assertIsNone(result)
        self.assertEqual(self.calls_by("harness"), [])

    def test_a_pinned_root_cell_gets_the_v2_rootfs_inside_the_bundle(self) -> None:
        self.ship_v2_rootfs()
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root",
                                HERMIT_E2E_V2_OCI_DIR=str(self.tmp / "elsewhere"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_V2_OCI_DIR"], "/src/bundle/v2-rootfs")

    # The mini-crypto seam is OFF unless the bundle ships the image: a
    # NO-MINI-CRYPTO bundle sets no bucket-image override (and drops a
    # caller's), so the harness argv is exactly today's.
    def ship_mini_crypto(self) -> None:
        (self.bundle / "mini-crypto" / "NO-MINI-CRYPTO").unlink()
        (self.bundle / "mini-crypto" / "oci-layout").write_text('{"imageLayoutVersion": "1.0.0"}\n')

    def test_a_bundle_that_declares_no_mini_crypto_names_no_bucket_image(self) -> None:
        done, _ = self.run_cell(
            backend="ptrace", cell_test="system-utils/openssl-rand",
            HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS="oci-dir:" + str(self.tmp / "elsewhere"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertIsNone(harness["env"]["HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS"])

    def test_a_system_utils_ptrace_cell_gets_the_bundle_mini_crypto_image(self) -> None:
        self.ship_mini_crypto()
        done, _ = self.run_cell(
            backend="ptrace", cell_test="system-utils/openssl-rand",
            HERMIT_E2E_GUEST_IMAGE="mini-crypto",
            HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS="oci-dir:" + str(self.tmp / "elsewhere"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS"],
                         "oci-dir:" + str(self.bundle / "mini-crypto"))

    def test_a_mini_crypto_image_does_not_reach_kvm_or_other_categories(self) -> None:
        self.ship_mini_crypto()
        for backend, cell_test in (("kvm", "system-utils/openssl-rand"), ("ptrace", TEST)):
            with self.subTest(backend=backend, cell_test=cell_test):
                self.calls.write_text("")
                done, _ = self.run_cell(backend=backend, cell_test=cell_test)
                self.assertEqual(done["status"], "passed", done)
                [harness] = self.calls_by("harness")
                self.assertIsNone(harness["env"]["HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS"])

    def test_a_mini_crypto_without_an_oci_layout_or_the_declaration_fails_the_cell(self) -> None:
        (self.bundle / "mini-crypto" / "NO-MINI-CRYPTO").unlink()
        done, result = self.run_cell()
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("holds no oci-layout and no NO-MINI-CRYPTO", details_json(done)["reason"])
        self.assertIsNone(result)
        self.assertEqual(self.calls_by("harness"), [])

    def test_a_cell_that_needs_the_mini_crypto_image_fails_when_the_bundle_ships_none(self) -> None:
        done, result = self.run_cell(
            backend="ptrace", cell_test="system-utils/openssl-rand",
            HERMIT_E2E_GUEST_IMAGE="mini-crypto")
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("needs the mini-crypto guest image", details_json(done)["reason"])
        self.assertIsNone(result)
        self.assertEqual(self.calls_by("harness"), [])

    def test_a_mini_crypto_with_both_an_image_and_the_declaration_fails_the_cell(self) -> None:
        self.ship_mini_crypto()
        (self.bundle / "mini-crypto" / "NO-MINI-CRYPTO").write_text("This bundle ships no mini-crypto image.\n")
        done, result = self.run_cell(backend="ptrace", cell_test="system-utils/openssl-rand")
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("holds both an oci-layout and NO-MINI-CRYPTO", details_json(done)["reason"])
        self.assertIsNone(result)
        self.assertEqual(self.calls_by("harness"), [])

    def test_a_system_utils_ptrace_cell_in_the_pinned_root_gets_the_inner_image_path(self) -> None:
        self.ship_mini_crypto()
        done, _ = self.run_cell(
            backend="ptrace", cell_test="system-utils/openssl-rand",
            HERMIT_E2E_CONTAINER="pinned-root", HERMIT_E2E_GUEST_IMAGE="mini-crypto")
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_BUCKET_IMAGE_SYSTEM_UTILS"],
                         "oci-dir:/src/bundle/mini-crypto")

    def test_a_direct_v2_cell_gets_the_decision_and_the_rootfs(self) -> None:
        (self.bundle / "v2-rootfs" / "NO-V2-ROOTFS").unlink()
        (self.bundle / "v2-rootfs" / "oci-layout").write_text('{"imageLayoutVersion": "1.0.0"}\n')
        done, _ = self.run_cell(
            backend="kvm", cell_test="data-handling/jq-json-transform",
            HERMIT_E2E_V2_DIRECT="1")
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_V2_DIRECT"], "1")
        self.assertEqual(harness["env"]["HERMIT_E2E_V2_OCI_DIR"], str(self.bundle / "v2-rootfs"))

    def test_a_direct_v2_cell_fails_when_the_bundle_ships_none(self) -> None:
        done, result = self.run_cell(
            backend="ptrace", cell_test="data-handling/jq-json-transform",
            HERMIT_E2E_V2_DIRECT="1")
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("runs in the bundle's v2 rootfs from the start", details_json(done)["reason"])
        self.assertIsNone(result)
        self.assertEqual(self.calls_by("harness"), [])

    def test_a_bundle_without_a_record_names_none(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_BUNDLE_RECORD=str(self.tmp / "elsewhere.json"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertIsNone(harness["env"]["HERMIT_E2E_BUNDLE_RECORD"])

    def test_an_re_cell_gets_the_record_but_no_digest_cache(self) -> None:
        (self.bundle / "BUNDLE_RECORD.json").write_text("{}\n")
        done, _ = self.run_cell(HERMIT_E2E_ROUTE="re", HERMIT_E2E_DIGEST_CACHE_DIR=str(self.tmp / "digests"),
                                HERMIT_E2E_SESSION_CENSUS=str(self.tmp / "census"))
        self.assertEqual(done["status"], "passed", done)
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_BUNDLE_RECORD"], str(self.bundle / "BUNDLE_RECORD.json"))
        self.assertIsNone(harness["env"]["HERMIT_E2E_DIGEST_CACHE_DIR"])
        self.assertIsNone(harness["env"]["HERMIT_E2E_SESSION_CENSUS"])

    def test_a_pinned_root_cell_gets_its_private_copys_record_and_no_digest_cache(self) -> None:
        (self.bundle / "BUNDLE_RECORD.json").write_text("{}\n")
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root",
                                HERMIT_E2E_BUNDLE_RECORD=str(self.tmp / "elsewhere.json"),
                                HERMIT_E2E_DIGEST_CACHE_DIR=str(self.tmp / "digests"),
                                HERMIT_E2E_SESSION_CENSUS=str(self.tmp / "census"))
        self.assertEqual(done["status"], "passed", done)
        [wrapper] = self.calls_by("wrapper")
        self.assertIn("HERMIT_E2E_BUNDLE_RECORD=/src/bundle/BUNDLE_RECORD.json", wrapper["command"])
        self.assertNotIn("HERMIT_E2E_BUNDLE_RECORD", wrapper["forwarded"])
        [harness] = self.calls_by("harness")
        self.assertEqual(harness["env"]["HERMIT_E2E_BUNDLE_RECORD"], "/src/bundle/BUNDLE_RECORD.json")
        self.assertIsNone(harness["env"]["HERMIT_E2E_DIGEST_CACHE_DIR"])
        self.assertIsNone(harness["env"]["HERMIT_E2E_SESSION_CENSUS"])
        self.assertIsNone(harness["env"]["HERMIT_E2E_SNAPSHOT_GIT"])

    def test_pinned_root_cell_drops_a_callers_cpu_scan_marker(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root",
                                HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN="1")
        self.assertEqual(done["status"], "passed", done)
        [wrapper] = self.calls_by("wrapper")
        self.assertNotIn("HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN", wrapper["forwarded"])
        [harness] = self.calls_by("harness")
        self.assertIsNone(harness["env"]["HERMIT_E2E_ALLOW_PROCESS_GROUP_CPU_SCAN"])

    # Every KVM ioctl passes a host BPF LSM program that takes one global lock, so a KVM
    # cell's CPU grows with the KVM cells beside it (timed-progress-bar: 3.6 s of CPU with
    # 8 at once, 16.6 s with 48, budget 24 s); local KVM cells share a few host-wide slots.
    def slot_env(self, slots: int, name: str = "kvm-slots") -> dict[str, str]:
        self.slot_dir = self.tmp / name
        self.slot_dir.mkdir()
        return {"HERMIT_E2E_KVM_SLOT_DIR": str(self.slot_dir), "FAKE_KVM_SLOT_DIR": str(self.slot_dir),
                "HERMIT_E2E_KVM_SLOTS": str(slots)}

    def hold_slot(self, n: int):
        f = open(self.slot_dir / f"slot.{n}", "a")
        self.addCleanup(f.close)
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return f

    def assert_slot_free(self, n: int) -> None:
        with open(self.slot_dir / f"slot.{n}", "a") as f:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)  # raises if still held

    def assert_no_slot_descriptor(self, harness: dict) -> None:
        held = [t for t in harness["fd_targets"] if t.startswith(str(self.slot_dir) + "/")]
        self.assertEqual(held, [], "the harness inherited a KVM slot's descriptor")

    def test_kvm_cell_waits_for_a_free_slot_and_holds_it_for_the_whole_run(self) -> None:
        for container in ("", "pinned-root"):
            with self.subTest(container=container):
                self.calls.write_text("")
                env = self.slot_env(2, "kvm-slots-" + (container or "host"))
                self.hold_slot(0)
                busy = self.hold_slot(1)
                threading.Timer(1.0, busy.close).start()
                done, result = self.run_cell("kvm", HERMIT_E2E_CONTAINER=container, CELL_DEADLINE_S="100",
                                             **env)
                self.assertIsNotNone(result)
                self.assertEqual(done["status"], "passed", done)
                # Slot 0 is held throughout and slot 1 only frees after 1 s, so holding slot 1
                # means the cell waited for it.
                self.assertEqual(result["kvm_slot"], "1", result)
                self.assertGreater(result["kvm_slot_wait_ms"], 0, result)
                # The wait comes out of the harness deadline (in the container, 15 s less again).
                self.assertLessEqual(result["deadline_s"], 84 if container else 99, result)
                [harness] = self.calls_by("harness")
                # slot.0 is the test's; slot.1, released by the test, is now the cell's.
                self.assertEqual(harness["slots"], {"slot.0": "locked", "slot.1": "locked"})
                self.assert_no_slot_descriptor(harness)
                self.assert_slot_free(1)

    def test_kvm_cell_with_no_free_slot_fails_by_name(self) -> None:
        # A cell used to run unadmitted after half its deadline, which is
        # how a sweep would defeat the pool when it matters most.
        env = self.slot_env(1)
        self.hold_slot(0)
        done, _ = self.run_cell("kvm", CELL_DEADLINE_S="10", **env)
        self.assertEqual(done["status"], "failed", done)
        details = details_json(done)
        self.assertEqual(details["outcome"], "NOT-RUN", details)
        self.assertTrue(details["reason"].startswith("NOT RUN (slot admission): "), details)
        # Every reader looks for the marker at the start of the details.
        self.assertTrue(done["details"].startswith("NOT RUN (slot admission): "), done)
        self.assertIn("no KVM slot came free within the shared 5s admission budget", details["reason"])
        self.assertEqual(len(self.calls_by("harness")), 0)

    def test_local_ptrace_cell_takes_a_tracing_slot(self) -> None:
        done, result = self.run_cell("ptrace", CELL_DEADLINE_S="100")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        self.assertNotEqual(result["tracing_slot"], "", result)
        self.assertEqual(result["kvm_slot"], "", result)

    def test_only_local_kvm_cells_take_a_slot(self) -> None:
        # Slot 0 is held and slot 1 does not exist. A cell that tries for a slot first opens
        # every slot file for append, which creates slot.1, before it takes a slot or waits for
        # one: the local KVM cell takes slot 1. A slot.1 that never appears therefore shows
        # that a cell did neither, however slowly a loaded host ran it.
        for backend, route in (("kvm", "local"), ("ptrace", "local"), ("dbt", "local"), ("kvm", "re")):
            with self.subTest(backend=backend, route=route):
                self.calls.write_text("")
                env = self.slot_env(2, f"kvm-slots-{backend}-{route}")
                self.hold_slot(0)
                done, result = self.run_cell(backend, HERMIT_E2E_ROUTE=route, CELL_DEADLINE_S="100",
                                             **env)
                self.assertIsNotNone(result)
                self.assertEqual(done["status"], "passed", done)
                [harness] = self.calls_by("harness")
                self.assert_no_slot_descriptor(harness)
                slot_files = sorted(p.name for p in self.slot_dir.iterdir())
                if (backend, route) == ("kvm", "local"):
                    self.assertEqual(result["kvm_slot"], "1", result)
                    self.assertEqual(harness["slots"], {"slot.0": "locked", "slot.1": "locked"})
                    self.assertEqual(slot_files, ["queue.lock", "slot.0", "slot.1"])
                else:
                    self.assertEqual((result["kvm_slot"], result["kvm_slot_wait_ms"]), ("", 0), result)
                    self.assertEqual(harness["slots"], {"slot.0": "locked"})
                    self.assertEqual(slot_files, ["slot.0"],
                                     "a cell that takes no slot must not try for one")

    def test_a_cell_leaves_a_free_slot_to_a_heavier_waiter_ahead(self) -> None:
        # The slot is free the whole time, and a four-slot waiter that came
        # first is still alive. Once it's gone, its ticket reserves nothing.
        env = self.slot_env(1)
        with open(self.slot_dir / "ticket.1.4", "w") as ahead:
            fcntl.flock(ahead, fcntl.LOCK_EX)
            done, _ = self.run_cell("kvm", CELL_DEADLINE_S="10", **env)
            self.assertEqual(done["status"], "failed", done)
            self.assertIn("no KVM slot came free", done["details"])
            self.assertEqual(len(self.calls_by("harness")), 0)
        done, _ = self.run_cell("kvm", CELL_DEADLINE_S="10", **env)
        self.assertEqual(done["status"], "passed", done)

    def test_a_broken_slot_pool_is_an_error_not_a_denial(self) -> None:
        # Only the poller's own "none" is a denial. A queue lock nobody
        # can open is a harness failure, and calling it not run would
        # hide a broken pool behind a scheduling story.
        env = self.slot_env(1)
        (self.slot_dir / "queue.lock").mkdir()
        done, _ = self.run_cell("kvm", CELL_DEADLINE_S="10", **env)
        self.assert_error(done, "slot poller gave no answer")

    def test_bad_kvm_slot_count_is_an_error(self) -> None:
        done, _ = self.run_cell("kvm", **dict(self.slot_env(1), HERMIT_E2E_KVM_SLOTS="0"))
        self.assert_error(done, "the KVM slot count must be a positive integer, not '0'")


    def assert_evidence(self, complete: bool, missing: str = "detlogs", **env: str) -> None:
        done, result = self.run_cell(**env)
        self.assertIsNotNone(result)
        details = details_json(done)
        if complete:
            self.assertEqual(done["status"], "passed", done)
            self.assertTrue(result["evidence_complete"], result)
        else:
            self.assertEqual(done["status"], "failed", done)
            self.assertEqual(details["outcome"], "ERROR")
            self.assertIn(missing, details["reason"])
            self.assertFalse(result["evidence_complete"], result)
            self.assertIn(missing, result["missing"])

    def test_matched_verify_with_only_the_golden_log_is_complete(self) -> None:
        self.assert_evidence(True)
        self.assert_evidence(True, FAKE_VERDICT="matched", FAKE_DETLOGS="1")

    def test_matched_verify_without_the_golden_log_is_an_error(self) -> None:
        self.assert_evidence(False, FAKE_VERDICT="matched", FAKE_DETLOGS="2")
        self.assert_evidence(False, FAKE_VERDICT="matched", FAKE_DETLOGS="")

    def test_matched_verify_that_kept_both_logs_is_an_error(self) -> None:
        # hermit deletes run 2's log after a match; finding it means the retention changed.
        self.assert_evidence(False, FAKE_VERDICT="matched", FAKE_DETLOGS="12")

    def test_unmatched_passing_verify_needs_both_logs(self) -> None:
        self.assert_evidence(True, FAKE_VERDICT="diverged", FAKE_DETLOGS="12")
        self.assert_evidence(False, FAKE_VERDICT="diverged", FAKE_DETLOGS="1")

    def test_retried_verify_is_judged_on_its_final_attempt(self) -> None:
        # Attempt 1 skid-overshot: no comparison, no verdict, only its
        # run 1 log. Attempt 2 matched and kept only the golden log.
        # The execution is complete on its final attempt's evidence,
        # exactly as a one-attempt matched pass is.
        self.assert_evidence(True, FAKE_SECOND_ATTEMPT="1", FAKE_VERDICT_1="",
                             FAKE_DETLOGS="1", FAKE_DETLOGS_2="1")
        # A final attempt that kept nothing is still incomplete.
        self.assert_evidence(False, FAKE_SECOND_ATTEMPT="1", FAKE_VERDICT_1="",
                             FAKE_DETLOGS="1", FAKE_DETLOGS_2="")
        # And a final unmatched attempt still needs both of its logs.
        self.assert_evidence(False, FAKE_SECOND_ATTEMPT="1", FAKE_VERDICT_1="",
                             FAKE_VERDICT_2="diverged", FAKE_DETLOGS_2="1")
        self.assert_evidence(True, FAKE_SECOND_ATTEMPT="1", FAKE_VERDICT_1="",
                             FAKE_VERDICT_2="diverged", FAKE_DETLOGS_2="12")

    def test_passing_verify_without_a_readable_verdict_file_is_an_error(self) -> None:
        # Both logs present, so only the verdict file itself can make these incomplete.
        for verify_json in ("missing", "garbage"):
            with self.subTest(verify_json=verify_json):
                self.assert_evidence(False, "verify-1.json", FAKE_VERIFY_JSON=verify_json,
                                     FAKE_DETLOGS="12")
        self.assert_evidence(False, "verify-1.json", FAKE_VERDICT="", FAKE_DETLOGS="12")
    def test_local_host_inapplicable_cell_is_a_skip_with_the_harness_reason(self) -> None:
        done, result = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="local")
        self.assertIsNotNone(result)
        self.assertEqual(done["test"], CELL)
        self.assertEqual(done["status"], "skipped", done)
        details = details_json(done)
        self.assertEqual(details["outcome"], "HOST-INAPPLICABLE")
        self.assertEqual(details["reason"],
                         "SKIP: NOT RUN, NOT a pass, no coverage: this machine lacks exact-branch-counter")
        self.assertEqual(result["harness_rc"], 1)

    def test_re_host_inapplicable_cell_still_fails_for_the_local_rerun(self) -> None:
        # ci/buck-e2e/run relies on the failure: it reruns the cell locally (Tpx retries are off).
        done, _ = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="re")
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("produced 2 test_done records", details_json(done)["reason"])

    # The harness's reason for a cell withheld on a worker whose exact branch counter failed
    # Reverie's validation: `hermit host-capabilities` names the kind in parentheses.
    AMD_SPECLOCKMAP_REASON = (
        "NOT RUN, NOT a pass, no coverage: this machine lacks exact-branch-counter (AMD EPYC "
        "9D64: Reverie performance-counter validation failed (AmdSpecLockMapShouldBeDisabled); "
        "`hermit run --strict` names the measured counts)")

    def test_an_amd_speclockmap_withholding_on_re_is_labelled_and_still_fails(self) -> None:
        # The label may change how the RE attempt reads, never that it fails: a skip would
        # end the cell with no run anywhere. It keeps exactly what ingest.py reads as an RE
        # withholding (route re, the host-inapplicable claim, no row), so the execution is
        # no attempt and the cell is rerun and judged on another host; test_buck_e2e_ingest's
        # test_an_amd_speclockmap_re_withholding_is_rerun_locally_and_judged_there ingests that.
        done, result = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="re",
                                     FAKE_WITHHELD_REASON=self.AMD_SPECLOCKMAP_REASON)
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "failed", done)
        reason = details_json(done)["reason"]
        self.assertTrue(reason.startswith("worker lacks a validated PMU (AMD SpecLockMap): "), reason)
        self.assertIn("produced 2 test_done records", reason)
        self.assertEqual(result["route"], "re")
        artifacts = self.tmp / "tpx" / "artifacts"
        summary = json.loads((artifacts / "summary.json").read_text())
        self.assertEqual(len(summary["host_inapplicable_cells"]), 1, summary)
        self.assertFalse((artifacts / "results.jsonl").exists()
                         and (artifacts / "results.jsonl").read_text().strip())

    def test_only_an_amd_speclockmap_withholding_is_labelled(self) -> None:
        # NEGATIVE CONTROLS: another validation kind on RE fails unlabelled; the same reason on
        # a local route is the usual skip, unlabelled.
        other = self.AMD_SPECLOCKMAP_REASON.replace("AmdSpecLockMapShouldBeDisabled", "IocPeriodBugDetected")
        done, _ = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="re",
                                FAKE_WITHHELD_REASON=other)
        self.assertEqual(done["status"], "failed", done)
        self.assertNotIn("worker lacks a validated PMU", details_json(done)["reason"])
        done, _ = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="local",
                                FAKE_WITHHELD_REASON=self.AMD_SPECLOCKMAP_REASON)
        self.assertEqual(done["status"], "skipped", done)
        self.assertNotIn("worker lacks a validated PMU", details_json(done)["reason"])

    # HERMIT_E2E_REQUIRE_HOST_CAPS=1: a CI host that must have the capability. A withheld
    # cell there is a failure naming the harness's reason, never a skip that reads as
    # coverage; every other verdict, and the RE route, are unchanged.
    def test_required_host_capability_turns_the_local_skip_into_a_failure(self) -> None:
        done, result = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="local",
                                     HERMIT_E2E_REQUIRE_HOST_CAPS="1")
        self.assertIsNotNone(result)
        self.assertEqual(done["test"], CELL)
        self.assertEqual(done["status"], "failed", done)
        details = details_json(done)
        self.assertEqual(details["outcome"], "ERROR")
        self.assertEqual(details["reason"],
                         "HOST-INAPPLICABLE on a local route with HERMIT_E2E_REQUIRE_HOST_CAPS=1, which "
                         "requires the capability here: NOT RUN, NOT a pass, no coverage: this machine "
                         "lacks exact-branch-counter")
        self.assertEqual(result["harness_rc"], 1)

    def test_require_host_caps_0_keeps_the_local_skip(self) -> None:
        done, _ = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="local",
                                HERMIT_E2E_REQUIRE_HOST_CAPS="0")
        self.assertEqual(done["status"], "skipped", done)

    def test_require_host_caps_leaves_a_passing_cell_passing(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_ROUTE="local", HERMIT_E2E_REQUIRE_HOST_CAPS="1")
        self.assertEqual(done["status"], "passed", done)

    def test_require_host_caps_on_re_keeps_the_plain_failure_tpx_retries(self) -> None:
        done, _ = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="re",
                                HERMIT_E2E_REQUIRE_HOST_CAPS="1")
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("produced 2 test_done records", details_json(done)["reason"])

    def test_an_invalid_require_host_caps_value_fails_the_cell(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_ROUTE="local", HERMIT_E2E_REQUIRE_HOST_CAPS="yes")
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("HERMIT_E2E_REQUIRE_HOST_CAPS must be 0 or 1, not 'yes'",
                      details_json(done)["reason"])

    # A host-image interpreter refusal: this host's own program interpreter refused every
    # run the harness made of the cell. Without the opt-in the harness keeps the cell's
    # FAIL, and so does cell.sh, on every route. With
    # HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS on a local route the harness records
    # it HOST-INAPPLICABLE: one row of kind host-image-interpreter-refusal (the attempt's
    # FAIL row goes to host-image-interpreter-refusals.jsonl), a skipped record of that
    # kind, and a run that failed only for measuring no cell. cell.sh treats that as a
    # withheld cell: a skip on a local route, a failure under
    # HERMIT_E2E_REQUIRE_HOST_CAPS=1 (no exemption), and off a local route a failure that
    # is never a skip, which ingest.py numbers as no attempt (F2).
    def baseline(self) -> Path:
        """A PASS baseline in which the cell failed: an earlier run's results.jsonl."""
        path = self.tmp / "baseline" / "results.jsonl"
        path.parent.mkdir(exist_ok=True)
        path.write_text(json.dumps({"test": TEST, "mode": MODE, "backend": BACKEND, "outcome": "FAIL",
                                    "attempt": 1}) + "\n")
        return path

    def recorded(self, **env: str) -> tuple[dict, dict | None]:
        """run_cell with the harness's output for a cell it recorded as a host-image
        interpreter refusal, under the opt-in, changed by ENV."""
        base = {"FAKE_OUTCOME": "HOST-INAPPLICABLE", "FAKE_WITHHELD_ERROR_KIND": INTERPRETER_REFUSAL,
                "FAKE_WITHHELD_ROW": "HOST-INAPPLICABLE", "FAKE_WITHHELD_ROW_KIND": INTERPRETER_REFUSAL,
                "FAKE_WITHHELD_REASON": INTERPRETER_REFUSAL_REASON,
                "HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS": str(self.baseline())}
        base.update(env)
        return self.run_cell(**base)

    def test_without_the_opt_in_an_interpreter_refused_cell_keeps_its_fail(self) -> None:
        # The default: the harness gets no --record-host-image-interpreter-refusals, and the
        # FAIL its attempt measured is the record on every route and under every
        # requirement; summary.json only names the refusal.
        for route in ("local", "re"):
            for require in ("", "0", "1"):
                with self.subTest(route=route, require_host_caps=require):
                    done, result = self.run_cell(FAKE_OUTCOME="FAIL", FAKE_REFUSAL_CLAIM="kept",
                                                 HERMIT_E2E_ROUTE=route, HERMIT_E2E_REQUIRE_HOST_CAPS=require)
                    self.assertIsNotNone(result)
                    self.assertEqual((done["status"], details_json(done)["outcome"]), ("failed", "FAIL"))
                    self.assertEqual((result["outcome"], result["harness_rc"]), ("FAIL", 1))
                    harness = self.calls_by("harness")[-1]
                    self.assertNotIn("--record-host-image-interpreter-refusals", harness["argv"])

    def test_the_opt_in_reaches_the_harness_on_a_local_route_only(self) -> None:
        baseline = self.baseline()
        with self.subTest("a host cell"):
            done, _ = self.run_cell(HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS=str(baseline))
            self.assertEqual(done["status"], "passed", done)
            [harness] = self.calls_by("harness")
            flag = harness["argv"].index("--record-host-image-interpreter-refusals")
            self.assertEqual(harness["argv"][flag + 1], str(baseline.resolve()))
            self.assertEqual(harness["baseline"], baseline.read_text())
        with self.subTest("a pinned-root cell gets its own copy at /src/refusal-baseline"):
            done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root",
                                    HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS=str(baseline))
            self.assertEqual(done["status"], "passed", done)
            harness = self.calls_by("harness")[-1]
            flag = harness["argv"].index("--record-host-image-interpreter-refusals")
            self.assertEqual(harness["argv"][flag + 1], "/src/refusal-baseline")
            self.assertEqual(harness["baseline"], baseline.read_text())
        with self.subTest("a directory of results is copied whole"):
            done, _ = self.run_cell(HERMIT_E2E_CONTAINER="pinned-root",
                                    HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS=str(baseline.parent))
            self.assertEqual(done["status"], "passed", done)
            self.assertEqual(self.calls_by("harness")[-1]["baseline"], ["results.jsonl"])
        with self.subTest("an RE cell runs without it, and its stderr says so"):
            done, _ = self.run_cell(HERMIT_E2E_ROUTE="re",
                                    HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS=str(baseline))
            self.assertEqual(done["status"], "passed", done)
            harness = self.calls_by("harness")[-1]
            self.assertNotIn("--record-host-image-interpreter-refusals", harness["argv"])
            self.assertIsNone(harness["baseline"])
            stderr = (self.tmp / "tpx" / "artifacts" / "harness.stderr").read_text()
            self.assertIn("cell.sh: HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS applies to local routes, "
                          "so the harness ran without --record-host-image-interpreter-refusals on route 're': "
                          "a refusal here stays a failure, and the cell runs again on another machine\n", stderr)

    def test_an_opt_in_that_names_nothing_readable_fails_a_local_cell(self) -> None:
        missing = self.tmp / "no-such-baseline.jsonl"
        done, result = self.run_cell(HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS=str(missing))
        self.assertEqual(done["status"], "failed", done)
        self.assertEqual(json.loads(done["details"])["reason"],
                         f"HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS names '{missing}', which is not a "
                         "readable results.jsonl or directory")
        self.assertIsNone(result)
        self.assertEqual(self.calls_by("harness"), [])
        # Off a local route the option is not passed, so it is not read either.
        done, _ = self.run_cell(HERMIT_E2E_ROUTE="re", HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS=str(missing))
        self.assertEqual(done["status"], "passed", done)

    def assert_recorded_skip(self, done: dict, result: dict | None) -> None:
        self.assertIsNotNone(result)
        self.assertEqual(done["test"], CELL)
        self.assertEqual(done["status"], "skipped", done)
        details = details_json(done)
        self.assertEqual(details["outcome"], "HOST-INAPPLICABLE")
        self.assertEqual(details["error_kind"], INTERPRETER_REFUSAL)
        self.assertEqual(details["reason"], "SKIP: " + INTERPRETER_REFUSAL_REASON)
        self.assertEqual(result["producer_completion"], {"version": 1, "status": "valid", "reason": None})
        # Its one row is the HOST-INAPPLICABLE the harness recorded, never a pass.
        self.assertEqual((result["outcome"], result["harness_rc"]), ("HOST-INAPPLICABLE", 1))

    def test_a_recorded_refusal_is_a_skip_on_a_local_route(self) -> None:
        for require in ("", "0"):
            with self.subTest(require_host_caps=require):
                done, result = self.recorded(HERMIT_E2E_ROUTE="local", HERMIT_E2E_REQUIRE_HOST_CAPS=require)
                self.assertIsNotNone(result)
                self.assert_recorded_skip(done, result)
                artifacts = self.tmp / "tpx" / "artifacts"
                held = [json.loads(line) for line in
                        (artifacts / "host-image-interpreter-refusals.jsonl").read_text().splitlines()]
                self.assertEqual([(r["test"], r["outcome"], r["attempt"]) for r in held], [(TEST, "FAIL", 1)])
                self.assertIn("host-image-interpreter-refusals.jsonl",
                              result["artifact_sha256"])
                self.assertTrue((self.tmp / "tpx" / "annotations"
                                 / "host-image-interpreter-refusals.jsonl.annotation").exists())

    def test_require_host_caps_fails_a_recorded_refusal_with_no_exemption(self) -> None:
        done, result = self.recorded(HERMIT_E2E_ROUTE="local", HERMIT_E2E_REQUIRE_HOST_CAPS="1")
        self.assertIsNotNone(result)
        self.assertEqual(done["test"], CELL)
        self.assertEqual(done["status"], "failed", done)
        details = details_json(done)
        self.assertEqual(details["outcome"], "ERROR")
        self.assertEqual(details["reason"],
                         "HOST-INAPPLICABLE on a local route with HERMIT_E2E_REQUIRE_HOST_CAPS=1, which requires "
                         "the capability here: " + INTERPRETER_REFUSAL_REASON)
        self.assertEqual(result["producer_completion"], {"version": 1, "status": "valid", "reason": None})

    def test_a_recorded_refusal_off_a_local_route_is_a_failure_never_a_skip(self) -> None:
        # The opt-in is never passed there, but a harness given the option among the
        # target's own flags still records; cell.sh fails it, so it runs again elsewhere.
        for require in ("", "0", "1"):
            with self.subTest(require_host_caps=require):
                done, result = self.recorded(HERMIT_E2E_ROUTE="re", HERMIT_E2E_REQUIRE_HOST_CAPS=require)
                self.assertIsNotNone(result)
                self.assertEqual(done["status"], "failed", done)
                details = details_json(done)
                self.assertEqual(details["outcome"], "ERROR")
                self.assertEqual(details["reason"],
                                 "HOST-INAPPLICABLE (host-image-interpreter-refusal) recorded off a local route "
                                 "(route 're'), where a refusal is a failure and never a skip; on RE the cell runs "
                                 "again on another machine: " + INTERPRETER_REFUSAL_REASON)
                self.assertEqual(result["producer_completion"], {"version": 1, "status": "valid", "reason": None})

    def test_each_part_of_the_recorded_refusal_is_needed_for_the_skip(self) -> None:
        # Each case changes one part of the harness's output; none is the recorded
        # refusal, so each is a failure, with or without HERMIT_E2E_REQUIRE_HOST_CAPS=1.
        # The FAIL row is the v2 shape (the attempt's row in results.jsonl beside a skipped
        # record), which is no longer a skip anywhere.
        generic = "harness rc=1 produced 2 test_done records"
        others = ("harness rc=1 recorded this cell HOST-INAPPLICABLE (host-image-interpreter-refusal) and failed "
                  "its run for more than measuring no cell: ")
        baseline_refusal = ("PASS -> HOST-INAPPLICABLE against the baseline /b/results.jsonl: "
                            f"{CELL} passed there (/b/results.jsonl)")
        cases = [
            ("another error kind on the record", generic, {"FAKE_WITHHELD_ERROR_KIND": "rootfs-unchecked"}),
            ("a row of no kind", generic, {"FAKE_WITHHELD_ROW_KIND": ""}),
            ("a row of another kind", generic, {"FAKE_WITHHELD_ROW_KIND": "rootfs-unchecked"}),
            ("the attempt's FAIL row (the v2 shape)", generic,
             {"FAKE_WITHHELD_ROW": "FAIL", "FAKE_WITHHELD_ROW_KIND": ""}),
            ("a PASS row", generic, {"FAKE_WITHHELD_ROW": "PASS"}),
            ("no row", generic, {"FAKE_WITHHELD_ROW": ""}),
            ("two rows", generic, {"FAKE_WITHHELD_ROW_COUNT": "2"}),
            ("a failed record", generic, {"FAKE_WITHHELD_STATUS": "failed"}),
            ("an outcome that is not HOST-INAPPLICABLE", generic, {"FAKE_WITHHELD_OUTCOME": "FAIL"}),
            ("a record for another cell", generic, {"FAKE_WITHHELD_TEST": "other_cell/strict@ptrace"}),
            ("no reason", generic, {"FAKE_WITHHELD_REASON": ""}),
            ("a run verdict that passed", generic, {"FAKE_RUN_VERDICT_STATUS": "passed"}),
            ("a harness that exited 0", "harness rc=0 produced 2 test_done records", {"FAKE_EXIT": "0"}),
            ("a run that did not fail for measuring no cell", generic,
             {"FAKE_RUN_FAILURES_ONLY": json.dumps(["cannot write the test-count file"])}),
            ("another run failure beside it", others + "cannot write the test-count file",
             {"FAKE_RUN_FAILURES": json.dumps(["cannot write the test-count file"])}),
            # F3: the harness's PASS baseline refused the record, which no route skips.
            ("the PASS baseline refusing it", others + baseline_refusal,
             {"FAKE_RUN_FAILURES": json.dumps([baseline_refusal])}),
        ]
        for name, needle, env in cases:
            for require in ("", "1"):
                with self.subTest(name, require_host_caps=require):
                    base = {"FAKE_OUTCOME": "HOST-INAPPLICABLE", "FAKE_WITHHELD_ERROR_KIND": INTERPRETER_REFUSAL,
                            "FAKE_WITHHELD_ROW": "HOST-INAPPLICABLE", "FAKE_WITHHELD_ROW_KIND": INTERPRETER_REFUSAL,
                            "FAKE_WITHHELD_REASON": INTERPRETER_REFUSAL_REASON,
                            "HERMIT_E2E_RECORD_HOST_IMAGE_INTERPRETER_REFUSALS": str(self.baseline())}
                    self.assert_rejected_everywhere(needle, HERMIT_E2E_ROUTE="local",
                                                    HERMIT_E2E_REQUIRE_HOST_CAPS=require, **{**base, **env})

    def test_a_capability_skip_worded_as_the_refusal_still_fails_under_require_host_caps(self) -> None:
        # The reason alone is never the refusal: a withheld cell that words its reason
        # like one is a withheld cell, which the requirement fails.
        done, _ = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="local",
                                HERMIT_E2E_REQUIRE_HOST_CAPS="1", FAKE_WITHHELD_REASON=INTERPRETER_REFUSAL_REASON)
        self.assertEqual(done["status"], "failed", done)
        self.assertEqual(details_json(done)["reason"],
                         "HOST-INAPPLICABLE on a local route with HERMIT_E2E_REQUIRE_HOST_CAPS=1, which requires "
                         "the capability here: " + INTERPRETER_REFUSAL_REASON)

    def test_interpreter_refusals_through_ingest(self) -> None:
        with self.subTest("recorded on a local route: its one HOST-INAPPLICABLE row is attempt 1"):
            self.assert_recorded_skip(*self.recorded(HERMIT_E2E_ROUTE="local"))
            for place, summary in self.assert_ingest_accepts().items():
                with self.subTest(ingest=place):
                    self.assertEqual((summary["final_outcomes"], summary["attempts"]),
                                     ({"HOST-INAPPLICABLE": 1}, {"1": 1}))
                    self.assertEqual(summary["interpreter_refused_on_re_executions"], 0)
                    bucket = self.tmp / "ingest" / place / "import" / "portable" / "manifest_cat"
                    rows = [json.loads(line) for line in (bucket / "results.jsonl").read_text().splitlines()]
                    self.assertEqual([(r["test"], r["outcome"], r["attempt"], r["error_kind"]) for r in rows],
                                     [(TEST, "HOST-INAPPLICABLE", 1, INTERPRETER_REFUSAL)])
                    imported = json.loads((bucket / "summary.json").read_text())
                    self.assertEqual(imported["host_inapplicable_cells"], [])
                    self.assertEqual(imported["host_image_interpreter_refusals"], 1)
                    self.assertEqual([c["recorded"] for c in imported["host_image_interpreter_refusal_cells"]],
                                     [True])
        with self.subTest("kept as its FAIL on a local route: the attempt it was"):
            self.run_cell(FAKE_OUTCOME="FAIL", FAKE_REFUSAL_CLAIM="kept")
            for summary in self.assert_ingest_accepts().values():
                self.assertEqual((summary["final_outcomes"], summary["attempts"],
                                  summary["interpreter_refused_on_re_executions"]), ({"FAIL": 1}, {"1": 1}, 0))
        with self.subTest("kept as its FAIL on RE, then a local pass: no attempt number"):
            done, _ = self.run_cell(FAKE_OUTCOME="FAIL", FAKE_REFUSAL_CLAIM="kept", HERMIT_E2E_ROUTE="re")
            self.assertEqual(done["status"], "failed", done)
            refused = self.snapshot("refused-on-re")
            self.run_cell()
            for summary in self.assert_ingest_accepts(2, [refused, self.snapshot("passed-after-refusal")]).values():
                self.assertEqual((summary["interpreter_refused_on_re_executions"], summary["final_outcomes"],
                                  summary["attempts"]), (1, {"PASS": 1}, {"1": 1}))
        with self.subTest("refused on RE only: listed for the local rerun"):
            self.run_cell(FAKE_OUTCOME="FAIL", FAKE_REFUSAL_CLAIM="kept", HERMIT_E2E_ROUTE="re")
            for route, proc in self.ingest("--withheld-on-re", str(self.tmp / "{route}-refused.txt")).items():
                with self.subTest(ingest=route):
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual(json.loads(proc.stdout)["withheld_on_re_every_execution"], 1)
                    self.assertEqual((self.tmp / f"{route}-refused.txt").read_text(), SLUG + "\n")
        with self.subTest("a refusal claim beside a passing row: ingest refuses it"):
            done, _ = self.run_cell(FAKE_REFUSAL_CLAIM="kept")
            self.assertEqual(done["status"], "passed", done)
            for route, proc in self.ingest().items():
                with self.subTest(ingest=route):
                    self.assertNotEqual(proc.returncode, 0, proc.stdout)
                    self.assertIn("names it a host-image interpreter refusal, but its rows are ['PASS']", proc.stderr)

    def test_a_cpu_profile_host_fact_by_route_and_requirement(self) -> None:
        # No opt-in reaches the harness and no baseline exists, yet the recorded row is
        # a skip locally, a failure where the host must qualify (the harness's own
        # refusal of it travels with the record), and a failure on RE that ingest.py
        # numbers as no attempt. A row of the other kind beside this record is invalid.
        base = {"FAKE_OUTCOME": "HOST-INAPPLICABLE",
                "FAKE_WITHHELD_ERROR_KIND": CPU_PROFILE_HOST_FACT,
                "FAKE_WITHHELD_ROW": "HOST-INAPPLICABLE",
                "FAKE_WITHHELD_ROW_KIND": CPU_PROFILE_HOST_FACT,
                "FAKE_WITHHELD_REASON": CPU_PROFILE_HOST_FACT_REASON}
        qualified = (f"HOST-INAPPLICABLE ({CPU_PROFILE_HOST_FACT}) {TEST} ({MODE}/{BACKEND}) on a "
                     f"host that must qualify (HERMIT_E2E_REQUIRE_HOST_CAPS=1): "
                     + CPU_PROFILE_HOST_FACT_REASON)
        with self.subTest("local: a skip, with its sidecar"):
            done, result = self.run_cell(HERMIT_E2E_ROUTE="local", **base)
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "skipped", done)
            details = details_json(done)
            self.assertEqual(details["error_kind"], CPU_PROFILE_HOST_FACT)
            self.assertEqual(details["reason"], "SKIP: " + CPU_PROFILE_HOST_FACT_REASON)
            self.assertNotIn("--record-host-image-interpreter-refusals",
                             self.calls_by("harness")[-1]["argv"])
            artifacts = self.tmp / "tpx" / "artifacts"
            held = [json.loads(line) for line in
                    (artifacts / "cpu-profile-host-facts.jsonl").read_text().splitlines()]
            self.assertEqual([(r["test"], r["outcome"]) for r in held], [(TEST, "ERROR")])
            self.assertIn("cpu-profile-host-facts.jsonl", result["artifact_sha256"])
            self.assertTrue((self.tmp / "tpx" / "annotations"
                             / "cpu-profile-host-facts.jsonl.annotation").exists())
            for summary in self.assert_ingest_accepts().values():
                self.assertEqual(summary["cpu_profile_host_fact_on_re_executions"], 0)
                self.assertEqual(summary["final_outcomes"], {"HOST-INAPPLICABLE": 1})
        with self.subTest("a host that must qualify: refused by name"):
            done, result = self.run_cell(
                HERMIT_E2E_ROUTE="local", HERMIT_E2E_REQUIRE_HOST_CAPS="1",
                FAKE_RUN_FAILURES=json.dumps([qualified]), **base)
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "failed", done)
            self.assertEqual(details_json(done)["reason"],
                             "HOST-INAPPLICABLE on a local route with "
                             "HERMIT_E2E_REQUIRE_HOST_CAPS=1, which requires the capability "
                             "here: " + CPU_PROFILE_HOST_FACT_REASON)
            self.assertEqual(result["producer_completion"],
                             {"version": 1, "status": "valid", "reason": None})
            # Another run failure beside that one is still invalid output.
            done, _ = self.run_cell(
                HERMIT_E2E_ROUTE="local", HERMIT_E2E_REQUIRE_HOST_CAPS="1",
                FAKE_RUN_FAILURES=json.dumps([qualified, "cannot write the test-count file"]),
                **base)
            self.assertEqual(done["status"], "failed", done)
            self.assertIn("failed its run for more than measuring no cell: "
                          "cannot write the test-count file", details_json(done)["reason"])
        with self.subTest("RE: a failure, and no attempt"):
            done, _ = self.run_cell(HERMIT_E2E_ROUTE="re", **base)
            self.assertEqual(done["status"], "failed", done)
            self.assertIn(f"HOST-INAPPLICABLE ({CPU_PROFILE_HOST_FACT}) recorded off a local "
                          "route", details_json(done)["reason"])
            fact = self.snapshot("cpu-fact-on-re")
            self.run_cell()
            for summary in self.assert_ingest_accepts(
                    2, [fact, self.snapshot("passed-after-cpu-fact")]).values():
                self.assertEqual((summary["cpu_profile_host_fact_on_re_executions"],
                                  summary["final_outcomes"], summary["attempts"]),
                                 (1, {"PASS": 1}, {"1": 1}))
        with self.subTest("the other kind's row beside this record"):
            done, _ = self.run_cell(HERMIT_E2E_ROUTE="local",
                                    **{**base, "FAKE_WITHHELD_ROW_KIND": INTERPRETER_REFUSAL})
            self.assertEqual(done["status"], "failed", done)

    # The human summary at the head of the record's details, for
    # --print-passing-details and TestX; the harness's JSON stays the last line.
    def test_a_passing_cell_leads_its_details_with_a_human_summary(self) -> None:
        done, _ = self.run_cell(FAKE_RUN_ARTIFACTS="1")
        self.assertEqual(done["status"], "passed", done)
        lines = done["details"].splitlines()
        self.assertEqual(details_json(done)["outcome"], "PASS")
        self.assertEqual(lines[0], f"{CELL}: PASS ({MODE} on the {BACKEND} backend)")
        self.assertEqual(lines[1], "  run 1: exit 0, 1.500 s wall, 7 INFO messages")
        self.assertEqual(lines[2], "  run 2: exit 0, 2.500 s wall, 7 INFO messages")
        self.assertEqual(lines[3], "  log comparison: matched (bitwise parity)")
        self.assertEqual(lines[4], "  guest stdout (cell__verify-runs__1__run1__stdout, last 20 lines):")
        self.assertEqual(lines[5:25], ["    guest line %d" % i for i in range(5, 25)])
        self.assertEqual(lines[25], "  report: cell__verify-1.json among this test's Tpx artifacts")
        self.assertEqual(lines[26], "  artifact_dir (below) was this cell's scratch directory, deleted when the test ended")
        self.assertEqual(len(lines), 28, lines)
        self.assertNotIn("kept_dir", details_json(done))

    def test_a_failing_cell_leads_its_details_with_the_summary_too(self) -> None:
        done, _ = self.run_cell(FAKE_RUN_ARTIFACTS="1", FAKE_OUTCOME="FAIL", FAKE_VERDICT="differed")
        self.assertEqual(done["status"], "failed", done)
        lines = done["details"].splitlines()
        self.assertEqual(details_json(done)["outcome"], "FAIL")
        self.assertEqual(lines[0], f"{CELL}: FAIL ({MODE} on the {BACKEND} backend)")
        self.assertEqual(lines[2], "  run 2: exit 3, 2.500 s wall, 8 INFO messages")
        self.assertEqual(lines[3], "  log comparison: differed (no bitwise parity)")

    def test_a_summary_without_run_artifacts_names_what_it_lacks(self) -> None:
        done, _ = self.run_cell()
        self.assertEqual(done["status"], "passed", done)
        lines = done["details"].splitlines()
        self.assertEqual(lines[:3], [f"{CELL}: PASS ({MODE} on the {BACKEND} backend)",
                                     "  log comparison: matched",
                                     "  report: cell__verify-1.json among this test's Tpx artifacts"])

    # HERMIT_E2E_KEEP_ARTIFACTS=1: one cell's artifact directory outlives
    # the scratch directory; never by default, never on RE.
    def test_kept_artifacts_are_one_cells_directory_named_in_the_summary(self) -> None:
        keep = self.tmp / "kept"
        done, result = self.run_cell(FAKE_RUN_ARTIFACTS="1", HERMIT_E2E_KEEP_ARTIFACTS="1",
                                     HERMIT_E2E_KEEP_DIR=str(keep))
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "passed", done)
        kept = keep / result["run_id"] / SLUG
        self.assertEqual(sorted(p.name for p in keep.iterdir()), [result["run_id"]])
        self.assertTrue((kept / "verify-1.json").is_file())
        self.assertTrue((kept / "verify-runs" / "1" / "run1" / "stdout").is_file())
        self.assertIn(f"  kept artifacts: {kept}", done["details"].splitlines())
        # The harness's artifact_dir names the deleted scratch copy; kept_dir names this one.
        record = details_json(done)
        self.assertEqual(record["kept_dir"], str(kept))
        self.assertEqual(record["outcome"], "PASS")
        self.assertFalse(Path(record["artifact_dir"]).exists())
        self.assertIn("  artifact_dir (below) was this cell's scratch directory, deleted when the test ended;"
                      " kept_dir names the kept copy", done["details"].splitlines())

    def test_no_artifacts_are_kept_by_default(self) -> None:
        keep = self.tmp / "kept"
        done, _ = self.run_cell(FAKE_RUN_ARTIFACTS="1", HERMIT_E2E_KEEP_DIR=str(keep))
        self.assertEqual(done["status"], "passed", done)
        self.assertFalse(keep.exists())
        self.assertNotIn("kept artifacts", done["details"])
        self.assertNotIn("kept_dir", details_json(done))

    def test_an_re_cell_keeps_nothing_and_says_so(self) -> None:
        keep = self.tmp / "kept"
        done, _ = self.run_cell(HERMIT_E2E_ROUTE="re", HERMIT_E2E_KEEP_ARTIFACTS="1",
                                HERMIT_E2E_KEEP_DIR=str(keep))
        self.assertFalse(keep.exists())
        self.assertIn("  not kept: HERMIT_E2E_KEEP_ARTIFACTS applies to local cells, this one ran on 're'",
                      done["details"].splitlines())

    def test_an_invalid_keep_artifacts_value_fails_the_cell(self) -> None:
        done, _ = self.run_cell(HERMIT_E2E_KEEP_ARTIFACTS="please")
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("HERMIT_E2E_KEEP_ARTIFACTS must be 0 or 1, not 'please'", details_json(done)["reason"])

    def test_host_inapplicable_cell_with_another_run_failure_still_fails(self) -> None:
        done, _ = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="local",
                                FAKE_RUN_FAILURES=json.dumps(["cannot write the test-count file"]))
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("produced 2 test_done records", details_json(done)["reason"])

    # The verdict normalizer: whatever the harness wrote or however it exited, cell.sh
    # prints exactly one record named for the cell (run_cell checks the count), and only a
    # well-formed passing record from a harness that exited 0 with complete evidence passes.
    def record(self, **fields) -> str:
        base = {"op": "test_done", "test": CELL, "status": "passed", "details": json.dumps({"outcome": "PASS"})}
        base.update(fields)
        return json.dumps({k: v for k, v in base.items() if v is not None}) + "\n"

    def assert_normalized_failure(self, needle: str, **env: str) -> dict:
        done, result = self.run_cell(**env)
        self.assertEqual(done["test"], CELL)
        self.assertEqual(done["status"], "failed", done)
        details = details_json(done)
        self.assertEqual(details["outcome"], "ERROR")
        self.assertIn(needle, details["reason"])
        self.assertIsNotNone(result)
        return result

    def test_a_passing_record_from_a_failed_harness_exit_fails(self) -> None:
        result = self.assert_normalized_failure("harness rc=1 after a passing record", FAKE_EXIT="1")
        self.assertEqual(result["harness_rc"], 1)
        self.assertTrue(result["evidence_complete"], "only the exit status fails this cell")

    def test_an_unreadable_payload_is_one_failed_record(self) -> None:
        self.assert_normalized_failure("unreadable tpx.jsonl", FAKE_TPX_RAW="{not json\n")

    def test_a_payload_line_that_is_not_an_object_is_one_failed_record(self) -> None:
        self.assert_normalized_failure("a record is not a JSON object", FAKE_TPX_RAW="[1, 2]\n")

    def test_a_record_without_a_valid_status_fails(self) -> None:
        for status in (None, 1, "ok"):
            with self.subTest(status=status):
                self.assert_normalized_failure("reported status", FAKE_TPX_RAW=self.record(status=status))

    def test_a_passing_record_without_object_details_fails(self) -> None:
        for details in (None, 7, json.dumps([1]), "not json"):
            with self.subTest(details=details):
                self.assert_normalized_failure("without JSON-object details",
                                               FAKE_TPX_RAW=self.record(details=details))

    def test_malformed_details_with_incomplete_evidence_fail(self) -> None:
        self.assert_normalized_failure("without JSON-object details", FAKE_VERIFY_JSON="missing",
                                       FAKE_TPX_RAW=self.record(details="not json"))

    def test_a_failed_record_with_malformed_details_stays_failed(self) -> None:
        self.assert_normalized_failure("without JSON-object details",
                                       FAKE_TPX_RAW=self.record(status="failed", details="not json"))

    def test_a_record_for_another_cell_fails_under_this_cells_name(self) -> None:
        self.assert_normalized_failure("reported test 'other/verify@ptrace'",
                                       FAKE_TPX_RAW=self.record(test="other/verify@ptrace"))

    def test_duplicate_records_for_the_cell_fail(self) -> None:
        self.assert_normalized_failure("produced 2 test_done records", FAKE_TPX_RAW=self.record() * 2)

    def test_a_withheld_pair_with_malformed_run_failures_fails(self) -> None:
        self.assert_normalized_failure("produced 2 test_done records", FAKE_OUTCOME="HOST-INAPPLICABLE",
                                       FAKE_RUN_FAILURES_ONLY="5")

    def test_a_withheld_pair_with_non_object_details_fails(self) -> None:
        run = json.dumps({"op": "test_done", "test": "test-harness/run-verdict", "status": "failed",
                          "details": json.dumps({"run_failures": [
                              "every one of the 1 selected cell(s) was host-inapplicable; nothing ran"]})}) + "\n"
        self.assert_normalized_failure("produced 2 test_done records", FAKE_EXIT="1",
                                       FAKE_TPX_RAW=self.record(status="skipped", details=json.dumps([])) + run)

    def test_a_guest_failure_with_valid_details_stays_a_failure(self) -> None:
        done, result = self.run_cell(FAKE_OUTCOME="FAIL")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "failed")
        self.assertEqual(details_json(done)["outcome"], "FAIL")
        self.assertEqual(result["harness_rc"], 1)

    def test_the_deadline_kills_the_harness_and_its_children(self) -> None:
        pid_file = self.tmp / "hang.pid"
        deadline_s = 11
        done, result = self.run_cell(FAKE_HANG_PID_FILE=str(pid_file), CELL_DEADLINE_S=str(deadline_s))
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "failed")
        # timeout(1) exits 124 when its SIGTERM ended the harness's process group and 137
        # when the SIGKILL after --kill-after did; either is the deadline.
        self.assertIn(result["harness_rc"], (124, 137))
        # The local route ran the harness under the --kill-after the backstop below assumes.
        (harness_timeout,) = [c["argv"] for c in self.calls_by("timeout")
                              if c["argv"][2].endswith("/bin/test-harness")]
        self.assertEqual(harness_timeout[0], f"--kill-after={KILL_AFTER_S}", harness_timeout)
        # By now timeout(1) has signalled the whole process group: SIGTERM at the deadline
        # and, had the harness outlived that, SIGKILL KILL_AFTER_S later. A child the signal
        # reached dies as soon as it is scheduled, but stays in /proc as a zombie until its
        # reaper waits for it; that reaper is whatever adopts the harness's orphans (a
        # subreaper or init), not this test, and under load it runs late. So the check is
        # that the child DIED, not that it is gone. The wait ends at the first observation
        # of its death; its backstop only catches a child the signals never reached. It is
        # the cell's own budget for that signal sequence, the deadline plus --kill-after:
        # a child outside the group keeps sleeping its 1000 s far past it.
        backstop_s = deadline_s + KILL_AFTER_S
        child, started = hung_child(pid_file)
        state = await_child_death(child, started, backstop_s)
        if state is not None:
            os.kill(child, 9)
        self.assertIsNone(state, f"the harness's child (pid {child}, state {state}) outlived the cell's "
                                 f"deadline: still alive {backstop_s} s after timeout(1) ended the harness")

    def assert_the_deadline_kills_the_hung_child(self, kind: str) -> None:
        """The deadline must end the fake harness's hung child of `kind` (FAKE_HANG_CHILD), with
        the assertions of test_the_deadline_kills_the_harness_and_its_children."""
        pid_file = self.tmp / "hang.pid"
        deadline_s = 11
        done, result = self.run_cell(FAKE_HANG_PID_FILE=str(pid_file), FAKE_HANG_CHILD=kind,
                                     CELL_DEADLINE_S=str(deadline_s))
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "failed")
        self.assertIn(result["harness_rc"], (124, 137))
        (harness_timeout,) = [c["argv"] for c in self.calls_by("timeout")
                              if c["argv"][2].endswith("/bin/test-harness")]
        self.assertEqual(harness_timeout[0], f"--kill-after={KILL_AFTER_S}", harness_timeout)
        backstop_s = deadline_s + KILL_AFTER_S
        child, started = hung_child(pid_file)
        state = await_child_death(child, started, backstop_s)
        if state is not None:
            os.kill(child, 9)
        self.assertIsNone(state, f"the harness's {kind} child (pid {child}, state {state}) outlived the "
                                 f"cell's deadline: still alive {backstop_s} s after timeout(1) ended the harness")
        # The sweep, not chance, ended it: its line names the child.
        stderr = (self.tmp / "tpx" / "artifacts" / "harness.stderr").read_text()
        self.assertRegex(stderr, rf"cell\.sh: SIGKILLed \d+ process\(es\) the harness left in its session \d+: "
                                 rf"(.*, )?{child} \(")

    def test_the_deadline_kills_a_child_that_ignores_sigterm(self) -> None:
        # timeout(1) sends its --kill-after SIGKILL only while the harness, its direct child,
        # is alive. The harness dies on the deadline's SIGTERM, so a member of its process
        # group that ignores SIGTERM is never sent the SIGKILL; the cell must still end it.
        self.assert_the_deadline_kills_the_hung_child("ignores-term")

    def test_the_deadline_kills_a_child_in_its_own_process_group(self) -> None:
        # The real harness starts each invocation (Hermit and its guests) in a process group of
        # its own, which timeout(1)'s group signals never reach; the cell must still end it.
        self.assert_the_deadline_kills_the_hung_child("own-group")

    def test_the_deadline_kills_a_multithreaded_child_whose_main_thread_exited(self) -> None:
        # /proc/<tgid>/stat shows the thread-group leader. A process whose main thread exited
        # while another thread runs on reads Z there, yet it is alive: the cell must end it,
        # not skip it as a zombie. Its liveness here counts threads, since c32's child_alive
        # rightly treats Z as dead for the single-threaded `sleep` only.
        pid_file = self.tmp / "hang.pid"
        deadline_s = 11
        done, result = self.run_cell(FAKE_HANG_PID_FILE=str(pid_file), FAKE_HANG_CHILD="leader-exited",
                                     CELL_DEADLINE_S=str(deadline_s))
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "failed")
        self.assertIn(result["harness_rc"], (124, 137))
        backstop_s = deadline_s + KILL_AFTER_S
        child, started = hung_child(pid_file)
        end = time.monotonic() + backstop_s
        while process_alive_counting_threads(child, started) and time.monotonic() < end:
            time.sleep(0.2)
        alive = process_alive_counting_threads(child, started)
        if alive:
            os.kill(child, 9)
        self.assertFalse(alive, f"the harness's leader-exited child (pid {child}) outlived the cell's deadline: "
                                f"its other thread still ran {backstop_s} s after timeout(1) ended the harness")

    def test_the_deadline_leaves_a_child_in_a_new_session(self) -> None:
        # The named limit, pinned: a process that left the harness's session with setsid(2)
        # is out of the cell's reach. It must SURVIVE the cell (the sweep never reaches
        # outside its session); the test then ends it itself.
        pid_file = self.tmp / "hang.pid"
        done, result = self.run_cell(FAKE_HANG_PID_FILE=str(pid_file), FAKE_HANG_CHILD="new-session",
                                     CELL_DEADLINE_S="11")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "failed")
        self.assertIn(result["harness_rc"], (124, 137))
        child, started = hung_child(pid_file)
        survived = child_alive(child, started)
        if survived:
            os.kill(child, 9)
        self.assertTrue(survived, f"the harness's new-session child (pid {child}) did not survive the cell: the "
                                  f"sweep reached outside the harness's session")

    def test_every_run_probes_the_session_sweeps_kill_primitive(self) -> None:
        # The sweep kills through a /proc directory fd used as a pidfd. A cell whose harness
        # leaves nothing behind never kills anything, so it must still try that primitive, on
        # itself with signal 0, and say so: a passing cell then proves the primitive works on
        # its host (the land condition's RE cell reads this line).
        done, _ = self.run_cell()
        self.assertEqual(done["status"], "passed", done)
        stderr = (self.tmp / "tpx" / "artifacts" / "harness.stderr").read_text()
        self.assertIn("cell.sh: session-sweep kill primitive OK: pidfd_send_signal(0) through /proc/self's "
                      "directory fd\n", stderr, "the cell never probed the session sweep's kill primitive")

    def test_a_failed_session_sweep_makes_the_cell_evidence_incomplete(self) -> None:
        # A sweep that cannot run (no python3, an old one, a refused syscall, a traceback) or
        # that leaves a member alive must not leave a passing cell: its exit status is
        # evidence, and a non-zero one fails the cell by name.
        bin_dir = self.tmp / "python-bin"
        write_exe(bin_dir / "python3", FAKE_PYTHON)
        env = {"PATH": f"{bin_dir}:{self.tmp / 'image-bin'}:{os.environ['PATH']}", "REAL_PYTHON": sys.executable}
        with self.subTest("the stand-in alone changes nothing"):
            done, result = self.run_cell(**env)
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "passed", done)
            self.assertEqual(result["missing"], [])
        with self.subTest("a sweep that exits non-zero"):
            done, result = self.run_cell(FAKE_SWEEP="crash", **env)
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "failed", "a failed session sweep left a passing cell")
            self.assertEqual(details_json(done)["reason"], "evidence incomplete: session-sweep", done)
            self.assertEqual(result["missing"], ["session-sweep"])

    def test_the_session_sweep_never_looks_a_process_up_by_its_bare_pid(self) -> None:
        # The sweep reads pids from /proc, numbered in the PID namespace of that /proc mount.
        # pidfd_open(pid) and kill(pid) resolve a number in the CALLER's namespace instead, so
        # where the two differ they reach no process (a false "outlived") or another one. The
        # sweep must read each process's stat through its /proc/<pid> directory fd and signal
        # that same fd (a /proc/<tgid> directory fd is a pidfd), never look a pid up again.
        text = CELL_SH.read_text()
        start = text.find("end_harness_session() {")
        end = text.find("\nPY\n}", start) if start >= 0 else -1
        self.assertGreater(end, start, "cell.sh has no session sweep (end_harness_session and its python) to check")
        sweep = text[start:end]
        for lookup in ("pidfd_open", "os.kill(", "os.killpg("):
            self.assertNotIn(lookup, sweep, f"the session sweep looks a process up by its bare pid ({lookup}), "
                                            f"which resolves in the caller's PID namespace, not the scanned /proc's")
        self.assertNotRegex(sweep, r"\bkill\s+-", "the session sweep kills by a bare pid with kill(1)")
        for needed in ("os.O_DIRECTORY", "dir_fd=", "signal.pidfd_send_signal("):
            self.assertIn(needed, sweep, f"the session sweep no longer signals a /proc directory fd ({needed})")

    def run_sweep(self, sidfile: Path, eacces_pid: int | None = None, backstop_s: str = "20",
                  timeout_s: float = 120, **knobs: str) -> subprocess.CompletedProcess:
        """cell.sh's own session sweep on SIDFILE with a backstop of `backstop_s`, through SWEEP_DOUBLE:
        with `eacces_pid`, opening that process's /proc stat fails EACCES; each keyword knob
        (enomem_pid, enomem_times, ignore_kill_pid, scan_count, fork_pidlog, fork_times, refuse_kill_pid,
        refuse_then_end, reuse_pid, reuse_log, miss_log, wrap_at, wrap_always, lastpid_count, lastpid_eacces,
        lastpid_text, lastpid_text_at, loadavg_foreign, nspid, hold_clock, delay_first_scan_s, clock_log) sets
        SWEEP_<KNOB>, as SWEEP_DOUBLE describes."""
        text = CELL_SH.read_text()
        start = text.find("end_harness_session() {")
        body = text.find("<<'PY'\n", start) + len("<<'PY'\n") if start >= 0 else -1
        end = text.find("\nPY\n}", body) if body >= 0 else -1
        self.assertTrue(0 <= start < body < end, "cell.sh has no session sweep (end_harness_session and its python) to run")
        source = self.tmp / "sweep.py"
        source.write_text(text[body:end] + "\n")
        env = {**os.environ, "SWEEP_SOURCE": str(source)}
        if eacces_pid is not None:
            env["SWEEP_EACCES_PID"] = str(eacces_pid)
        env.update({f"SWEEP_{k.upper()}": str(v) for k, v in knobs.items()})
        return subprocess.run([sys.executable, "-c", SWEEP_DOUBLE, str(sidfile), backstop_s], env=env,
                              capture_output=True, text=True, timeout=timeout_s)

    def start_forking_member(self) -> tuple[subprocess.Popen, Path, Path]:
        """FORKING_MEMBER in a session of its own (its pid is the session id), once its handler is set."""
        log, ready = self.tmp / "forks.txt", self.tmp / "member.ready"
        member = subprocess.Popen([sys.executable, "-c", FORKING_MEMBER, str(log), str(ready)], start_new_session=True)
        end = time.monotonic() + 30
        while not ready.exists() and member.poll() is None and time.monotonic() < end:
            time.sleep(0.05)
        self.assertTrue(ready.exists(), "the forking member never set its handler")
        sidfile = self.tmp / "member.sid"
        sidfile.write_text(f"{member.pid}\n")
        return member, log, sidfile

    def test_a_child_forked_just_before_its_parents_kill_is_killed_too(self) -> None:
        # The kill passes scan /proc again after each pass. A child forked before its parent's
        # SIGKILL landed already exists then (the kernel links it under the lock that signal
        # delivery takes), and that rescan must find and kill it; the wait polls only held fds,
        # so nothing else would. The double makes the member fork once, just before its kill.
        member, log, sidfile = self.start_forking_member()
        children: list[int] = []
        try:
            swept = self.run_sweep(sidfile, fork_pidlog=str(log), fork_times="1")
            children = [int(x) for x in log.read_text().split()] if log.exists() else []
            states = {c: proc_state(c) for c in children}
        finally:
            kill_session_leftovers(children + [member.pid], member.pid)
            member.wait()
        self.assertEqual(len(children), 1, swept.stdout + swept.stderr)
        (child,) = children
        self.assertEqual(swept.returncode, 0, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 2 process\(es\) the harness left in its session "
                                       rf"{member.pid}: .*\b{child} \(")
        self.assertTrue((state := states[child]) is None or state[0] in ("Z", "X"),
                        f"the child {child}, forked just before its parent's kill, was left alive: {states[child]}")

    def start_reaped_forking_member(self, where: Path) -> tuple[subprocess.Popen, int, Path, Path]:
        """FORKING_MEMBER in a session of its own under REAPING_PARENT, once its handler is set, with its files in
        WHERE: (the parent, the member's pid, which is the session id, the fork log, the session-id file)."""
        log, ready, pidfile = where / "forks.txt", where / "member.ready", where / "member.pid"
        parent = subprocess.Popen([sys.executable, "-c", REAPING_PARENT, FORKING_MEMBER, str(log), str(ready),
                                   str(pidfile)])
        end = time.monotonic() + 30
        while not (ready.exists() and pidfile.exists()) and parent.poll() is None and time.monotonic() < end:
            time.sleep(0.05)
        self.assertTrue(ready.exists() and pidfile.exists(), "the reaped forking member never set its handler")
        member = int(pidfile.read_text())
        sidfile = where / "member.sid"
        sidfile.write_text(f"{member}\n")
        return parent, member, log, sidfile

    def fork_from(self, pid: int, log: Path) -> int:
        """Have the FORKING_MEMBER process PID fork one child (SIGUSR1), and return that child's pid from LOG."""
        def count() -> int:
            return len(log.read_text().split()) if log.exists() else 0

        before = count()
        fd = os.pidfd_open(pid)
        try:
            signal.pidfd_send_signal(fd, signal.SIGUSR1)
        finally:
            os.close(fd)
        end = time.monotonic() + 10
        while count() <= before and time.monotonic() < end:
            time.sleep(0.01)
        self.assertGreater(count(), before, f"{pid} forked no child")
        return int(log.read_text().split()[-1])

    def test_a_member_at_a_pid_reused_during_the_sweep_is_killed(self) -> None:
        # The sweep tells processes apart by the directory fd it kept for each, never by a bare
        # pid. A member it has already handled (sent SIGKILL, or failed to kill by name) may be
        # released, and its pid may then name a new member; that new member must be killed, not
        # skipped as already handled. The kernel reuses a pid only once it has been released and
        # its pid counter has come round, which a test cannot arrange on a shared host, so the
        # double plants the reuse. A live session leader's pid is never reused (it stays the
        # session's id while any member lives), so the reuse is planted at a non-leader member's:
        # the leader forks that member first; in the sweep, the leader forks one more child just
        # before its kill; once the non-leader member has been released (the subreaper reaps it),
        # that child forks one more, which the double shows to the sweep at the non-leader's pid.
        for refuse in (False, True):
            with self.subTest("a member whose kill failed" if refuse else "a member sent SIGKILL"):
                where = self.tmp / ("refused" if refuse else "killed")
                where.mkdir()
                parent, leader, log, sidfile = self.start_reaped_forking_member(where)
                planted, children = where / "reuse.txt", []
                try:
                    member = self.fork_from(leader, log)
                    knobs = {"fork_pidlog": str(log), "fork_times": "1", "reuse_pid": str(member),
                             "reuse_log": str(planted)}
                    if refuse:
                        knobs.update(refuse_kill_pid=str(member), refuse_then_end="1")
                    swept = self.run_sweep(sidfile, **knobs)
                    children = [int(x) for x in log.read_text().split()] if log.exists() else []
                    states = {c: proc_state(c) for c in children}
                finally:
                    children = children or ([int(x) for x in log.read_text().split()] if log.exists() else [])
                    kill_session_leftovers(children + [leader], leader)
                    parent.wait()
                self.assertTrue(planted.exists(),
                                f"the double did not plant the reused pid: {swept.stdout}{swept.stderr}")
                reused, child = (int(x) for x in planted.read_text().split())
                self.assertEqual((reused, len(children), children[0], children[-1]), (member, 3, member, child),
                                 swept.stdout)
                self.assertNotEqual(member, leader)
                self.assertTrue((state := states[child]) is None or state[0] in ("Z", "X"),
                                f"the member shown at the reused pid {member} (really {child}) was left alive: "
                                f"{states[child]}; {swept.stdout}")
                if refuse:
                    self.assertNotEqual(swept.returncode, 0, swept.stdout + swept.stderr)
                    self.assertRegex(swept.stdout, rf"cell\.sh: could not SIGKILL 1 process\(es\) of the harness "
                                                   rf"session {leader}: {member} \(\S+\) \S+: EPERM")
                    self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 3 process\(es\) the harness left in its "
                                                   rf"session {leader}: ")
                else:
                    self.assertEqual(swept.returncode, 0, swept.stdout + swept.stderr)
                    self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 4 process\(es\) the harness left in its "
                                                   rf"session {leader}: ")

    def test_a_member_whose_kill_fails_is_named_and_not_retried_while_it_is_there(self) -> None:
        # A member whose kill fails (EPERM, planted) fails the sweep by name. While that same
        # process is still there, the sweep must count it as handled, not take it for a new member
        # at each scan and retry it until the backstop. The double counts the sweep's /proc scans:
        # the first, the one after its kill pass, the one that confirms it, and at most one counted
        # re-scan if some host entry happened to be unreadable. The double holds the sweep's clock
        # until its first kill pass and makes its first /proc scan 4 s slow (a loaded host): the
        # backstop counts from that kill pass, so no load can spend it before the kill is tried.
        child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
        scans = self.tmp / "scans.txt"
        try:
            sidfile = self.tmp / "member.sid"
            sidfile.write_text(f"{child.pid}\n")
            swept = self.run_sweep(sidfile, backstop_s="3", refuse_kill_pid=str(child.pid), scan_count=str(scans),
                                   hold_clock="1", delay_first_scan_s="4")
        finally:
            child.kill()
            child.wait()
        self.assertNotEqual(swept.returncode, 0, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, rf"cell\.sh: could not SIGKILL 1 process\(es\) of the harness session "
                                       rf"{child.pid}: {child.pid} \(sleep\) \S+: EPERM")
        self.assertNotRegex(swept.stdout, r"still appearing after \d+ kill pass", "the sweep retried the member at "
                                                                                "each scan until the backstop")
        count = int(scans.read_text())
        self.assertLessEqual(count, 4, f"the sweep scanned all of /proc {count} times for one member whose kill failed")

    def test_a_member_born_where_a_scan_has_passed_is_found_by_the_confirming_scan(self) -> None:
        # A scan lists /proc in pid order, so it misses a member born at a number it has already
        # passed whose parent exits before the scan reaches the parent (a detaching daemon; the
        # pid counter lies below the parent's number after any wrap since the parent's birth). So
        # one scan that finds no new member is not enough: a second must confirm it. The double
        # plants the miss: the leader forks a child just before its kill; at the start of the next
        # scan that child forks one more and is ended by the double, and the scan does not list
        # the new child, as if its number lay behind the scan's position.
        where = self.tmp / "missed"
        where.mkdir()
        parent, leader, log, sidfile = self.start_reaped_forking_member(where)
        missed, children = where / "missed.txt", []
        try:
            swept = self.run_sweep(sidfile, fork_pidlog=str(log), fork_times="1", miss_log=str(missed))
            children = [int(x) for x in log.read_text().split()] if log.exists() else []
            states = {c: proc_state(c) for c in children}
        finally:
            children = children or ([int(x) for x in log.read_text().split()] if log.exists() else [])
            kill_session_leftovers(children + [leader], leader)
            parent.wait()
        self.assertTrue(missed.exists(), f"the double did not plant the missed member: {swept.stdout}{swept.stderr}")
        child = int(missed.read_text())
        self.assertEqual((len(children), children[-1]), (2, child), swept.stdout)
        self.assertTrue((state := states[child]) is None or state[0] in ("Z", "X"),
                        f"the member a scan missed ({child}) was left alive: {states[child]}; {swept.stdout}")
        self.assertEqual(swept.returncode, 0, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 2 process\(es\) the harness left in its session "
                                       rf"{leader}: .*\b{child} \(")
        self.assertIn("cell.sh: session-sweep confirmed: two consecutive scans found no new member", swept.stdout)

    def test_a_pid_counter_wrap_across_the_confirming_scans_starts_a_new_pair(self) -> None:
        # Two scans that find no new member confirm each other only if the pid counter did not
        # wrap between the read before the first and the read after the second; after a wrap, a
        # new pair must confirm. The double makes the counter wrap once, at the sweep's fourth
        # read of the counter, the last field of /proc/loadavg (one at the start, one before each of
        # the first two scans, then the one after the second, quiet, scan). The double plants the
        # counter, never from the real one: 4000000 and up before that read, 300 and up from it on.
        # The sweep must then scan a new pair, at least five scans in all.
        child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
        scans, reads = self.tmp / "scans.txt", self.tmp / "lastpid-reads.txt"
        try:
            sidfile = self.tmp / "member.sid"
            sidfile.write_text(f"{child.pid}\n")
            swept = self.run_sweep(sidfile, wrap_at="4", lastpid_count=str(reads), scan_count=str(scans))
        finally:
            child.kill()
            child.wait()
        self.assertEqual(swept.returncode, 0, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, r"cell\.sh: session-sweep pid counter wrapped across its two confirming scans "
                                       r"\(\d+ -> 300\), so it scans again")
        self.assertRegex(swept.stdout, r"cell\.sh: session-sweep confirmed: two consecutive scans found no new member, "
                                       r"and the pid counter did not wrap between them \(\d+ -> \d+\)")
        self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 1 process\(es\) the harness left in its session "
                                       rf"{child.pid}: {child.pid} \(sleep\)")
        self.assertGreaterEqual(int(scans.read_text()), 5, swept.stdout)
        self.assertGreaterEqual(int(reads.read_text()), 6, swept.stdout)

    def test_a_proc_of_another_pid_namespace_or_no_readable_counter_fails_the_sweep_by_name(self) -> None:
        # The pid counter (the last field of /proc/loadavg) is the reader's own pid namespace's, so
        # the confirming check means nothing for a /proc of another namespace, nothing without the
        # counter, and nothing if /proc/loadavg is not procfs's own file (a bind mount such as
        # LXCFS prints its own numbers): each must fail the sweep by name before it kills anything.
        # The double plants each: the NSpid line of /proc/self/status names two numbers (the /proc
        # of an outer namespace); opening /proc/loadavg fails EACCES; or its fd reports a device
        # other than /proc/self's.
        cases: tuple[tuple[dict[str, Any], str], ...] = (({"nspid": "4242 7"}, "the /proc it scans belongs to another pid namespace (NSpid 4242 7 "),
                              ({"lastpid_eacces": "1"}, "cannot read the pid counter in /proc/loadavg ("),
                              ({"loadavg_foreign": "1"}, "/proc/loadavg is not procfs's own file (its device is "))
        for knobs, reason in cases:
            with self.subTest(knobs=knobs):
                child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
                try:
                    sidfile = self.tmp / "member.sid"
                    sidfile.write_text(f"{child.pid}\n")
                    swept = self.run_sweep(sidfile, **knobs)
                finally:
                    child.kill()
                    child.wait()
                self.assertNotEqual(swept.returncode, 0, swept.stdout + swept.stderr)
                self.assertIn("cell.sh: session-sweep failed: " + reason, swept.stdout)
                self.assertNotIn("SIGKILLed", swept.stdout)

    def test_a_counter_still_wrapping_at_the_backstop_fails_the_sweep_by_name(self) -> None:
        # Scanning past the backstop is bounded: if the pid counter still wraps across every pair
        # of confirming scans when the backstop expires, the sweep cannot tell whether a scan
        # missed a member, so it must name that and fail (exit 4), never print "confirmed". The
        # double plants the counter, never from the real one: 4000000 at the first read, then each
        # read one below the read before it, so each pair's read after its second scan is below its
        # read before the first, and every value stays positive. The double holds the sweep's clock
        # until its first kill pass and makes its first /proc scan 3 s slow (a loaded host): the
        # backstop counts from that kill pass, and the sweep must still scan for its whole 2 s after it.
        child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
        clock = self.tmp / "clock.txt"
        try:
            sidfile = self.tmp / "member.sid"
            sidfile.write_text(f"{child.pid}\n")
            swept = self.run_sweep(sidfile, backstop_s="2", wrap_always="1", hold_clock="1", delay_first_scan_s="3",
                                   clock_log=str(clock))
        finally:
            child.kill()
            child.wait()
        self.assertEqual(swept.returncode, 4, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, r"cell\.sh: the pid counter still wrapped across a pair of confirming scans when "
                                       r"the 2 s backstop expired \(\d+ -> \d+\)")
        self.assertNotIn("session-sweep confirmed", swept.stdout)
        self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 1 process\(es\) the harness left in its session "
                                       rf"{child.pid}: {child.pid} \(sleep\)")
        self.assertGreaterEqual(float(clock.read_text()), 2, "the sweep stopped scanning before its 2 s backstop")

    def test_a_counter_that_is_not_a_non_negative_integer_is_unreadable_by_name(self) -> None:
        # The last field of /proc/loadavg is a pid count, so only ASCII digits are one. Anything
        # else (here "-1") must make the counter unreadable by name, never be reported or compared
        # as a value: at the first read the sweep fails before any kill (exit 3); from the third
        # read on (after the first scan has killed the member) it stops scanning, still waits for
        # and reports the member, names the read, and fails (exit 4). The double plants the field.
        why = "cannot read the pid counter in /proc/loadavg: its last field is not a non-negative integer (it read "
        for at, code in (("1", 3), ("3", 4)):
            with self.subTest(read=at):
                child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
                try:
                    sidfile = self.tmp / "member.sid"
                    sidfile.write_text(f"{child.pid}\n")
                    swept = self.run_sweep(sidfile, lastpid_text="-1", lastpid_text_at=at)
                    state = proc_state(child.pid)
                finally:
                    child.kill()
                    child.wait()
                self.assertEqual(swept.returncode, code, swept.stdout + swept.stderr)
                self.assertNotIn("-1 ->", swept.stdout)
                self.assertNotIn("session-sweep confirmed", swept.stdout)
                if code == 3:
                    self.assertIn(f"cell.sh: session-sweep failed: {why}", swept.stdout)
                    self.assertNotIn("SIGKILLed", swept.stdout)
                    continue
                self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 1 process\(es\) the harness left in its session "
                                               rf"{child.pid}: {child.pid} \(sleep\)")
                self.assertIn(f"cell.sh: the sweep stopped scanning when a read of its pid counter failed: {why}",
                              swept.stdout)
                self.assertTrue(state is None or state[0] in ("Z", "X"), f"the killed member was not waited for: {state}")

    def test_a_counter_read_failing_mid_sweep_still_reports_and_waits(self) -> None:
        # A read of the pid counter that fails after the sweep has started killing must not lose
        # what it did: the sweep stops scanning, still waits for and reports the members it
        # killed, names the failed read and fails (exit 4). The double makes opening /proc/loadavg
        # fail EACCES from the sweep's third read on (the first at the start, the second before
        # its first scan, which kills the member, the third before its next scan).
        child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
        try:
            sidfile = self.tmp / "member.sid"
            sidfile.write_text(f"{child.pid}\n")
            swept = self.run_sweep(sidfile, lastpid_eacces="3")
            state = proc_state(child.pid)
        finally:
            child.kill()
            child.wait()
        self.assertEqual(swept.returncode, 4, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 1 process\(es\) the harness left in its session "
                                       rf"{child.pid}: {child.pid} \(sleep\)")
        self.assertIn("cell.sh: the sweep stopped scanning when a read of its pid counter failed: cannot read the pid "
                      "counter in /proc/loadavg (", swept.stdout)
        self.assertTrue(state is None or state[0] in ("Z", "X"), f"the killed member was not waited for: {state}")

    def test_a_counter_read_failing_at_the_confirming_read_still_reports_and_waits(self) -> None:
        # The same must hold at the counter's other read, the one after the second scan of a pair
        # that found no new member. The double makes opening /proc/loadavg fail EACCES from the
        # sweep's fourth read on: the first at the start, the second before its first scan, which
        # kills the member, the third before the next scan, which starts a pair, and the fourth
        # after the scan that would confirm it. The count of reads shows the fourth was the last.
        child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
        try:
            sidfile, counted = self.tmp / "member.sid", self.tmp / "lastpid-count.txt"
            sidfile.write_text(f"{child.pid}\n")
            swept = self.run_sweep(sidfile, lastpid_eacces="4", lastpid_count=str(counted))
            state = proc_state(child.pid)
        finally:
            child.kill()
            child.wait()
        self.assertEqual(swept.returncode, 4, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 1 process\(es\) the harness left in its session "
                                       rf"{child.pid}: {child.pid} \(sleep\)")
        self.assertIn("cell.sh: the sweep stopped scanning when a read of its pid counter failed: cannot read the pid "
                      "counter in /proc/loadavg (", swept.stdout)
        self.assertNotIn("session-sweep confirmed", swept.stdout)
        self.assertEqual(counted.read_text().strip(), "4", "the failed read was not the confirming one")
        self.assertTrue(state is None or state[0] in ("Z", "X"), f"the killed member was not waited for: {state}")

    def test_a_failed_counter_read_keeps_the_last_scans_unreadable_entries_named(self) -> None:
        # A failed read of the counter ends the scans, so the entries the last scan could not read
        # must still be named in the report. The double makes the member's stat fail EACCES, and
        # opening /proc/loadavg fail from the sweep's third read on: the second read precedes the
        # scan that cannot read the member, which then re-scans once, and the third precedes that
        # re-scan.
        child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
        try:
            sidfile = self.tmp / "member.sid"
            sidfile.write_text(f"{child.pid}\n")
            swept = self.run_sweep(sidfile, child.pid, lastpid_eacces="3")
        finally:
            child.kill()
            child.wait()
        self.assertEqual(swept.returncode, 4, swept.stdout + swept.stderr)
        self.assertIn("cell.sh: the sweep stopped scanning when a read of its pid counter failed: cannot read the pid "
                      "counter in /proc/loadavg (", swept.stdout)
        self.assertIn(f"cell.sh: could not read 1 /proc entry, so the sweep cannot tell whether they are in the harness "
                      f"session {child.pid}: {child.pid}: opening /proc/{child.pid}/stat: EACCES", swept.stdout)

    def test_a_member_that_keeps_forking_hits_the_backstop_and_is_named(self) -> None:
        # A member that keeps forking escapes each kill pass, since its children are born between
        # the scan and the kill. The kill passes must stop at the same backstop as the wait, name
        # what is still appearing, and fail: without that bound the sweep chases until Tpx kills
        # the cell, and Tpx returns no artifacts from a remote action it kills. The double makes
        # every member fork a child just before its kill, so each pass finds a new one. The double
        # holds the sweep's clock until its first kill pass and makes its first /proc scan 4 s slow (a
        # loaded host): the backstop counts from that kill pass, so the passes run for its whole 3 s,
        # and the backstop must expire then.
        member, log, sidfile = self.start_forking_member()
        children: list[int] = []
        clock = self.tmp / "clock.txt"
        try:
            swept = self.run_sweep(sidfile, backstop_s="3", timeout_s=45, fork_pidlog=str(log), fork_times="0",
                                   hold_clock="1", delay_first_scan_s="4", clock_log=str(clock))
        finally:
            children = [int(x) for x in log.read_text().split()] if log.exists() else []
            kill_session_leftovers(children + [member.pid], member.pid)
            member.wait()
        self.assertNotEqual(swept.returncode, 0, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, rf"cell\.sh: 1 process\(es\) of the harness session {member.pid} still "
                                       rf"appearing after \d+ kill pass\(es\) when the 3 s backstop expired: \d+ \(")
        self.assertGreaterEqual(len(children), 2, "the member did not keep forking")
        self.assertGreaterEqual(float(clock.read_text()), 3, "the kill passes stopped before their 3 s backstop")

    def test_a_session_member_the_sweep_cannot_read_fails_it_by_name(self) -> None:
        # Only a missing /proc entry (ENOENT) or a process that has gone (ESRCH) means gone. Any
        # other error reading a session member's stat (a permission or I/O error) must fail the
        # sweep by name, never count that live member as gone and pass. A process in a session
        # of its own (its pid is the session id) stands in for what the harness left.
        for planted in (False, True):
            with self.subTest("an EACCES read of the member's stat" if planted else "control: no planted error"):
                child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
                try:
                    sidfile = self.tmp / "member.sid"
                    sidfile.write_text(f"{child.pid}\n")
                    swept = self.run_sweep(sidfile, child.pid if planted else None)
                finally:
                    child.kill()
                    child.wait()
                if not planted:
                    # The same sweep, without the double's error, kills the member and passes.
                    self.assertEqual(swept.returncode, 0, swept.stdout + swept.stderr)
                    self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 1 process\(es\) the harness left in its "
                                                   rf"session {child.pid}: {child.pid} \(sleep\)")
                    continue
                self.assertNotEqual(swept.returncode, 0, "the sweep passed with a live session member it could not "
                                                         f"read: {swept.stdout}")
                self.assertIn(f"{child.pid}: opening /proc/{child.pid}/stat: EACCES", swept.stdout)
                self.assertIn("cell.sh: session-sweep failed: ", swept.stdout)

    def test_a_member_sigkill_cannot_end_is_waited_for_without_rescanning_proc(self) -> None:
        # Once every member has been sent SIGKILL the session cannot grow (a process with SIGKILL
        # pending cannot fork), so a member that outlives SIGKILL is waited for through the
        # /proc directory fd the sweep holds, never by scanning all of /proc again: on a host-wide
        # filesystem stall, every hung cell would otherwise burn about half a CPU rescanning. The
        # double drops the sweep's SIGKILL to one live member, which stays alive to a 3 s backstop,
        # and counts the sweep's /proc scans: the first, the one after its kill pass, the one that
        # confirms it, and at most one counted re-scan if some host entry happened to be unreadable.
        # The double holds the sweep's clock until its first kill pass and makes its first /proc scan
        # 4 s slow (a loaded host): the backstop counts from that kill pass, so the sweep must wait
        # for its whole 3 s after it.
        child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
        scans = self.tmp / "scans.txt"
        clock = self.tmp / "clock.txt"
        try:
            sidfile = self.tmp / "member.sid"
            sidfile.write_text(f"{child.pid}\n")
            swept = self.run_sweep(sidfile, backstop_s="3", ignore_kill_pid=str(child.pid), scan_count=str(scans),
                                   hold_clock="1", delay_first_scan_s="4", clock_log=str(clock))
        finally:
            child.kill()
            child.wait()
        self.assertNotEqual(swept.returncode, 0, swept.stdout + swept.stderr)
        self.assertRegex(swept.stdout, rf"cell\.sh: 1 process\(es\) of the harness session {child.pid} outlived SIGKILL "
                                       rf"for 3 s: {child.pid} \(sleep\) ")
        count = int(scans.read_text())
        self.assertLessEqual(count, 4, f"the sweep scanned all of /proc {count} times while it waited 3 s for one held "
                                       f"member")
        self.assertGreaterEqual(float(clock.read_text()), 3, "the sweep stopped waiting before its 3 s backstop")

    def test_one_counted_rescan_absorbs_a_transient_read_error_then_fails_closed(self) -> None:
        # A transient error reading one host entry (ENOMEM) must not fail the cell: when a scan
        # finds no member left to kill but holds an unreadable entry, the sweep scans exactly once
        # more and says so with its count. An error that persists past that one re-scan still
        # fails the sweep by name.
        for times, passes in (("1", True), ("0", False)):
            with self.subTest("a transient ENOMEM" if passes else "a persistent ENOMEM"):
                child = subprocess.Popen(["sleep", "1000"], start_new_session=True)
                try:
                    sidfile = self.tmp / "member.sid"
                    sidfile.write_text(f"{child.pid}\n")
                    swept = self.run_sweep(sidfile, enomem_pid=str(child.pid), enomem_times=times)
                finally:
                    child.kill()
                    child.wait()
                rescans = re.findall(r"^cell\.sh: session-sweep re-scan (\d+) of 1: 1 /proc entry could not be read: "
                                     rf"{child.pid}: opening /proc/{child.pid}/stat: ENOMEM$", swept.stdout, re.M)
                self.assertEqual(rescans, ["1"], swept.stdout)
                if passes:
                    self.assertEqual(swept.returncode, 0, swept.stdout + swept.stderr)
                    self.assertRegex(swept.stdout, rf"cell\.sh: SIGKILLed 1 process\(es\) the harness left in its "
                                                   rf"session {child.pid}: {child.pid} \(sleep\)")
                else:
                    self.assertNotEqual(swept.returncode, 0, swept.stdout)
                    self.assertIn(f"could not read 1 /proc entry, so the sweep cannot tell whether they are in the "
                                  f"harness session {child.pid}: {child.pid}: opening /proc/{child.pid}/stat: ENOMEM",
                                  swept.stdout)

    def test_the_sweeps_backstop_is_what_tpx_leaves_the_cell(self) -> None:
        # The sweep's backstop bounds a hang on wall time, so it must not gate a cell that can
        # pass on a short wall clock: cell.sh gives it what Tpx's timeout leaves the cell when the
        # sweep starts, less 15 s for the rest of the cell, and at least 5 s.
        for tpx_timeout_s, floor in ((600, False), (15, True)):
            with self.subTest(tpx_timeout_s=tpx_timeout_s):
                done, result = self.run_cell(TPX_TIMEOUT_SEC=str(tpx_timeout_s))
                self.assertIsNotNone(result)
                self.assertEqual(done["status"], "passed", done)
                stderr = (self.tmp / "tpx" / "artifacts" / "harness.stderr").read_text()
                backstops = re.findall(r"^cell\.sh: session-sweep backstop (\d+) s$", stderr, re.M)
                self.assertEqual(len(backstops), 1, stderr)
                backstop_s = int(backstops[0])
                if floor:
                    self.assertEqual(backstop_s, 5, "the backstop's 5 s floor")
                    continue
                elapsed_ceil_s = (result["wall_ms"] + 999) // 1000
                self.assertLessEqual(backstop_s, tpx_timeout_s - 15)
                self.assertGreaterEqual(backstop_s, tpx_timeout_s - 15 - elapsed_ceil_s)

    # Each of these changes one part of the withheld pair; each must stay a plain failure,
    # not a skip, so every clause of cell.sh's withheld_here predicate is pinned.
    def assert_withheld_variant_fails(self, **env: str) -> None:
        done, _ = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="local", **env)
        self.assertEqual(done["test"], CELL)
        self.assertEqual(done["status"], "failed", done)
        self.assertIn("produced 2 test_done records", details_json(done)["reason"])

    def test_a_skipped_record_for_another_cell_still_fails(self) -> None:
        self.assert_withheld_variant_fails(FAKE_WITHHELD_TEST="other_cell/strict@ptrace")

    def test_a_skipped_record_whose_outcome_is_not_host_inapplicable_still_fails(self) -> None:
        self.assert_withheld_variant_fails(FAKE_WITHHELD_OUTCOME="FAIL")

    def test_a_host_inapplicable_record_that_is_not_skipped_still_fails(self) -> None:
        self.assert_withheld_variant_fails(FAKE_WITHHELD_STATUS="failed")

    def test_a_single_run_failure_other_than_the_vacuity_refusal_still_fails(self) -> None:
        self.assert_withheld_variant_fails(
            FAKE_RUN_FAILURES_ONLY=json.dumps(["cannot write the test-count file"]))

    # The import boundary: cell.sh's artifacts, as testx lists an execution that ran
    # remotely and as Buck leaves one that ran locally in buck-out, go through ingest.py,
    # which accepts an execution only when result.json records that cell.sh accepted the
    # harness output (producer_completion), whatever evidence_complete says.
    def ingest(self, *extra: str, executions: list[Path] | None = None) -> dict[str, subprocess.CompletedProcess]:
        """Run ingest.py over this cell's executions (default: the last run_cell's
        artifacts), in Tpx order, fetched with testx and read locally."""
        executions = executions or [self.tmp / "tpx" / "artifacts"]
        fake = self.tmp / "testx"
        buck_out = self.tmp / "buck-out-test-execution"
        for d in (fake, buck_out):
            shutil.rmtree(d, ignore_errors=True)
        listing = []
        for i, artifacts in enumerate(executions, 1):
            shutil.copytree(artifacts, fake / "art" / f"RUN.{i}.{100 * i}")
            listing.append({"test_details": {"name": f"//ci/buck-e2e:cell - {CELL}", "id": i}, "end_time": 100 * i,
                            "artifacts": [{"name": p.name} for p in sorted(artifacts.iterdir())]})
            shutil.copytree(artifacts, buck_out / "c" / f"t{i}" / "default" / "artifacts_directory")
        (fake / "list-RUN.json").write_text(json.dumps({"results": {"test_results": listing}}))
        write_exe(self.tmp / "bin" / "testx", ingest_test.FAKE_TESTX)
        plan = self.tmp / "plan.json"
        plan.write_text(json.dumps({"cells": [{"test": TEST, "mode": MODE, "backend": BACKEND,
                                               "lane": "portable", "category": "cat"}]}))
        procs = {}
        for route, local in (("remote", []), ("local", ["--local-artifacts", str(buck_out)])):
            top = self.tmp / "ingest" / route
            shutil.rmtree(top, ignore_errors=True)
            procs[route] = subprocess.run(
                [sys.executable, str(CI / "buck-e2e" / "ingest.py"), "--plan", str(plan),
                 "--out", str(top / "import"), "--work", str(top / "work"), *local,
                 *(a.replace("{route}", route) for a in extra), "RUN"],
                capture_output=True, text=True, timeout=120,
                env=dict(os.environ, TESTX=str(self.tmp / "bin" / "testx"), FAKE_TESTX_DIR=str(fake)))
        return procs

    def assert_ingest_refuses(self, *needles: str) -> None:
        for route, proc in self.ingest().items():
            with self.subTest(ingest=route):
                self.assertNotEqual(proc.returncode, 0, proc.stdout)
                if "unreadable results.jsonl" in needles:
                    # ingest.py parses the rows before it reads result.json, and refuses there.
                    self.assertIn("json.decoder.JSONDecodeError", proc.stderr)
                    expected = ()
                else:
                    self.assertIn("without a valid producer completion", proc.stderr)
                    expected = needles
                for needle in expected:
                    self.assertIn(needle, proc.stderr)
                self.assertFalse((self.tmp / "ingest" / route / "import").exists(), "nothing is imported")

    def assert_ingest_accepts(self, source_count: int = 1, executions: list[Path] | None = None) -> dict[str, dict]:
        summaries = {}
        for route, proc in self.ingest(executions=executions).items():
            with self.subTest(ingest=route):
                self.assertEqual(proc.returncode, 0, proc.stderr)
                summaries[route] = json.loads(proc.stdout)
                self.assertEqual(summaries[route]["sources"],
                                 {"testx" if route == "remote" else "local": source_count})
        return summaries

    def assert_rejected_everywhere(self, needle: str, **env: str) -> None:
        """cell.sh reports the cell failed and records why it rejected the harness output,
        and ingest.py refuses the execution from both places."""
        result = self.assert_normalized_failure(needle, **env)
        completion = result["producer_completion"]
        self.assertEqual(completion["version"], 1)
        self.assertEqual(completion["status"], "invalid", result)
        self.assertIn(needle, completion["reason"])
        self.assert_ingest_refuses(needle)

    def test_control_1_a_pass_then_a_failed_exit_is_refused_by_tpx_and_ingest(self) -> None:
        self.assert_rejected_everywhere("harness rc=1 after a passing record", FAKE_EXIT="1")
        result = json.loads((self.tmp / "tpx" / "artifacts" / "result.json").read_text())
        self.assertTrue(result["evidence_complete"], "only the exit status rejects these complete logs")
        self.assertEqual(result["outcome"], "PASS")
        # Refused, but its logs are kept as a failed execution's evidence first.
        for route, proc in self.ingest("--failed-verify-logs", str(self.tmp / "kept-{route}")).items():
            with self.subTest(ingest=route, kept="logs"):
                self.assertNotEqual(proc.returncode, 0, proc.stdout)
                kept = self.tmp / f"kept-{route}"
                files = {str(p.relative_to(kept)): p.read_bytes() for p in kept.rglob("*")
                         if p.is_file() and p.name != "index.jsonl" and p.name != "hermit-stderr.tail"}
                self.assertEqual(files, {f"{result['run_id']}/verify-logs/verify-1/run1_log_detlog": b"run 1 detlog line 0\n"})
        with self.subTest("a passing row and no record"):
            self.assert_rejected_everywhere("harness rc=1 produced 0 test_done records",
                                            FAKE_EXIT="1", FAKE_TPX_RAW="")
        # The withheld pair with rows it never writes: whatever the route, not a skip.
        pair = self.record(status="skipped", details=json.dumps({"outcome": "HOST-INAPPLICABLE", "reason": "probe"}))
        pair += json.dumps({"op": "test_done", "test": "test-harness/run-verdict", "status": "failed",
                            "details": json.dumps({"run_failures": [
                                "every one of the 1 selected cell(s) was host-inapplicable; "
                                "a run that executed no cell is not a pass"]})}) + "\n"
        for route in ("local", "re"):
            with self.subTest(f"a withheld pair over a passing row with complete evidence on {route}"):
                self.assert_rejected_everywhere("harness rc=1 produced 2 test_done records", HERMIT_E2E_ROUTE=route,
                                                FAKE_TPX_RAW=pair, FAKE_EXIT="1")
                result = json.loads((self.tmp / "tpx" / "artifacts" / "result.json").read_text())
                self.assertEqual((result["outcome"], result["evidence_complete"]), ("PASS", True))
            for row in ("PASS", "FAIL"):
                with self.subTest(f"a withheld pair with a {row} row on {route}"):
                    self.assert_rejected_everywhere("harness rc=1 produced 2 test_done records",
                                                    FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE=route,
                                                    FAKE_WITHHELD_ROW=row)
            with self.subTest(f"a withheld pair with unreadable rows on {route}"):
                self.assert_rejected_everywhere("unreadable results.jsonl", FAKE_OUTCOME="HOST-INAPPLICABLE",
                                                HERMIT_E2E_ROUTE=route, FAKE_RESULTS_RAW="{not json\n")
            with self.subTest(f"a withheld pair whose run verdict passed on {route}"):
                self.assert_rejected_everywhere("harness rc=1 produced 2 test_done records",
                                                FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE=route,
                                                FAKE_RUN_VERDICT_STATUS="passed")

    def test_control_2_a_malformed_passing_payload_is_refused_by_tpx_and_ingest(self) -> None:
        cases = [
            ("unreadable", "unreadable tpx.jsonl", {"FAKE_TPX_RAW": "{not json\n"}),
            ("no outcome", "a passing record with outcome None",
             {"FAKE_TPX_RAW": self.record(details=json.dumps({"reason": "ok"}))}),
            ("a non-string outcome", "a passing record with outcome 7",
             {"FAKE_TPX_RAW": self.record(details=json.dumps({"outcome": 7}))}),
            ("a contradictory outcome", "a passing record with outcome 'FAIL'",
             {"FAKE_TPX_RAW": self.record(details=json.dumps({"outcome": "FAIL"}))}),
            ("a row that contradicts it", "reported outcome 'PASS' but its rows say 'FAIL'",
             {"FAKE_OUTCOME": "FAIL", "FAKE_EXIT": "0", "FAKE_TPX_RAW": self.record()}),
            ("duplicate records", "produced 2 test_done records", {"FAKE_TPX_RAW": self.record() * 2}),
            ("no record from a harness that exited 0", "harness rc=0 produced 0 test_done records",
             {"FAKE_OUTCOME": "FAIL", "FAKE_EXIT": "0", "FAKE_TPX_RAW": ""}),
            ("unreadable rows", "unreadable results.jsonl", {"FAKE_RESULTS_RAW": "{not json\n"}),
            ("no row", "reported outcome 'PASS' but its rows say 'nothing'", {"FAKE_RESULTS_RAW": ""}),
        ]
        for name, needle, env in cases:
            with self.subTest(name):
                self.assert_rejected_everywhere(needle, **env)

    def test_control_2_the_no_result_pair_is_recognized_exactly(self) -> None:
        def pair(own_test=CELL, own_status="failed", own_details=None, run_status="failed",
                 failures=("only 0 of 1 selected cells returned a result",), extra=""):
            own = own_details if own_details is not None else {"outcome": None, "reason": "the selected cell returned no result"}
            return (json.dumps({"op": "test_done", "test": own_test, "status": own_status, "details": json.dumps(own)}) + "\n"
                    + json.dumps({"op": "test_done", "test": "test-harness/run-verdict", "status": run_status,
                                  "details": json.dumps({"run_failures": list(failures)})}) + "\n" + extra)
        with self.subTest("the harness's own pair: a valid failure"):
            done, result = self.run_cell(FAKE_OUTCOME="NO-RESULT")
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "failed", done)
            self.assertEqual(details_json(done), {"outcome": None, "reason": "the selected cell returned no result"})
            self.assertEqual(result["producer_completion"], {"version": 1, "status": "valid", "reason": None})
        with self.subTest("the same pair from the raw payload: a valid failure"):
            done, result = self.run_cell(FAKE_TPX_RAW=pair(), FAKE_RESULTS_RAW="", FAKE_EXIT="1")
            self.assertIsNotNone(result)
            self.assertEqual((done["status"], result["producer_completion"]["status"]), ("failed", "valid"))
        no_row = {"FAKE_RESULTS_RAW": "", "FAKE_EXIT": "1"}
        cases = [
            ("exit 0", "harness rc=0 produced 2 test_done records", dict(no_row, FAKE_EXIT="0", FAKE_TPX_RAW=pair())),
            ("beside a row", "harness rc=1 produced 2 test_done records",
             {"FAKE_OUTCOME": "FAIL", "FAKE_TPX_RAW": pair()}),
            ("an additional run failure", "produced 2 test_done records",
             dict(no_row, FAKE_TPX_RAW=pair(failures=("only 0 of 1 selected cells returned a result",
                                                      "cannot write the test-count file")))),
            ("another run failure", "produced 2 test_done records",
             dict(no_row, FAKE_TPX_RAW=pair(failures=("only 0 of 2 selected cells returned a result",)))),
            ("another cell's record", "produced 2 test_done records",
             dict(no_row, FAKE_TPX_RAW=pair(own_test="other/verify@ptrace"))),
            ("a skipped own record", "produced 2 test_done records", dict(no_row, FAKE_TPX_RAW=pair(own_status="skipped"))),
            ("an own record with an outcome", "produced 2 test_done records",
             dict(no_row, FAKE_TPX_RAW=pair(own_details={"outcome": "ERROR"}))),
            ("an own record without an outcome", "produced 2 test_done records",
             dict(no_row, FAKE_TPX_RAW=pair(own_details={"reason": "the selected cell returned no result"}))),
            ("a run verdict that passed", "produced 2 test_done records", dict(no_row, FAKE_TPX_RAW=pair(run_status="passed"))),
            ("a third record", "produced 3 test_done records",
             dict(no_row, FAKE_TPX_RAW=pair(extra=self.record(test="other/verify@ptrace", status="failed",
                                                              details=json.dumps({"outcome": "FAIL"}))))),
            ("the cell's record alone", "a failed record with outcome None",
             dict(no_row, FAKE_TPX_RAW=pair().splitlines(keepends=True)[0])),
        ]
        for name, needle, env in cases:
            with self.subTest(name):
                self.assert_rejected_everywhere(needle, **env)

    def diagnostic_skip(self, **details) -> str:
        """The record the harness writes for an excused diagnostic failure."""
        return self.record(status="skipped", details=json.dumps(dict({"outcome": "FAIL", "reason": "excused"}, **details)))

    def test_control_3_a_valid_diagnostic_skip_survives_and_a_malformed_one_does_not(self) -> None:
        done, result = self.run_cell(FAKE_OUTCOME="FAIL", FAKE_EXIT="0", FAKE_TPX_RAW=self.diagnostic_skip())
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "skipped", done)
        self.assertEqual(details_json(done)["outcome"], "FAIL")
        self.assertEqual(result["producer_completion"], {"version": 1, "status": "valid", "reason": None})
        self.assert_ingest_accepts()
        with self.subTest("a failed ERROR with its ERROR row stays a valid failure"):
            done, result = self.run_cell(FAKE_OUTCOME="ERROR")
            self.assertIsNotNone(result)
            self.assertEqual((done["status"], details_json(done)["outcome"]), ("failed", "ERROR"))
            self.assertEqual(result["producer_completion"], {"version": 1, "status": "valid", "reason": None})
            self.assert_ingest_accepts()
        # (name, reason, payload, the row's outcome[, raw rows]): only an excused FAIL is a lone skip.
        cases = [
            ("a PASS outcome", "a skipped record with outcome 'PASS'", self.diagnostic_skip(outcome="PASS"), "FAIL"),
            ("a non-string outcome", "a skipped record with outcome 7", self.diagnostic_skip(outcome=7), "FAIL"),
            ("an ERROR outcome with its ERROR row", "a skipped record with outcome 'ERROR'",
             self.diagnostic_skip(outcome="ERROR"), "ERROR"),
            ("a lone HOST-INAPPLICABLE and no row", "a skipped record with outcome 'HOST-INAPPLICABLE'",
             self.diagnostic_skip(outcome="HOST-INAPPLICABLE"), "FAIL", ""),
            ("a row that contradicts it", "reported outcome 'FAIL' but its rows say 'ERROR'",
             self.diagnostic_skip(), "ERROR"),
            ("non-object details", "reported skipped without JSON-object details",
             self.record(status="skipped", details="not json"), "FAIL"),
            ("duplicate records", "produced 2 test_done records", self.diagnostic_skip() * 2, "FAIL"),
        ]
        for name, needle, raw, row, *rows_raw in cases:
            with self.subTest(name):
                self.assert_rejected_everywhere(needle, FAKE_OUTCOME=row, FAKE_EXIT="0", FAKE_TPX_RAW=raw,
                                                **({"FAKE_RESULTS_RAW": rows_raw[0]} if rows_raw else {}))

    def test_control_4_valid_outcomes_keep_their_meaning_through_ingest(self) -> None:
        valid = {"version": 1, "status": "valid", "reason": None}
        with self.subTest("PASS, rc 0"):
            done, result = self.run_cell()
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "passed", done)
            self.assertEqual(result["producer_completion"], valid)
            self.assertEqual(self.assert_ingest_accepts()["remote"]["evidence_complete_executions"], 1)
        with self.subTest("a guest FAIL, rc 1"):
            done, result = self.run_cell(FAKE_OUTCOME="FAIL")
            self.assertIsNotNone(result)
            self.assertEqual((done["status"], details_json(done)["outcome"]), ("failed", "FAIL"))
            self.assertEqual((result["harness_rc"], result["producer_completion"]), (1, valid))
            self.assert_ingest_accepts()
        with self.subTest("withheld locally, rc 1"):
            done, result = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="local")
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "skipped", done)
            self.assertEqual((result["harness_rc"], result["producer_completion"]), (1, valid))
            self.assert_ingest_accepts()
        with self.subTest("withheld on RE, rc 1"):
            # Failed, never skipped; ingest.py names it for the local rerun (Tpx retries are off).
            done, result = self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="re")
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "failed", done)
            self.assertIn("produced 2 test_done records", details_json(done)["reason"])
            self.assertEqual((result["harness_rc"], result["producer_completion"]), (1, valid))
            for route, proc in self.ingest("--withheld-on-re", str(self.tmp / "{route}-rerun.txt")).items():
                with self.subTest(ingest=route):
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual(json.loads(proc.stdout)["withheld_on_re_every_execution"], 1)
                    self.assertEqual((self.tmp / f"{route}-rerun.txt").read_text(), SLUG + "\n")

    def snapshot(self, name: str) -> Path:
        """A copy of the last run_cell's artifacts: one execution of the cell, for ingest."""
        return Path(shutil.copytree(self.tmp / "tpx" / "artifacts", self.tmp / "executions" / name))

    def test_control_4_retry_history_keeps_every_attempt_through_ingest(self) -> None:
        valid = {"version": 1, "status": "valid", "reason": None}
        with self.subTest("a deadline kill, then a pass"):
            pid_file = self.tmp / "hang.pid"
            done, result = self.run_cell(FAKE_HANG_PID_FILE=str(pid_file), CELL_DEADLINE_S="11")
            self.assertIsNotNone(result)
            child, started = hung_child(pid_file)
            if child_alive(child, started):
                os.kill(child, 9)
            self.assertEqual(done["status"], "failed", done)
            self.assertIn("produced 0 test_done records", details_json(done)["reason"])
            self.assertEqual(result["producer_completion"], valid, "a harness death is a failure, not invalid output")
            killed = self.snapshot("killed")
            self.run_cell()
            for summary in self.assert_ingest_accepts(2, [killed, self.snapshot("passed")]).values():
                self.assertEqual((summary["no_row_executions"], summary["final_outcomes"]), (1, {"PASS": 1}))
                self.assertEqual(summary["attempts"], {"2": 1}, "the pass shows the attempt before it")
        with self.subTest("no result, then a pass"):
            done, result = self.run_cell(FAKE_OUTCOME="NO-RESULT")
            self.assertIsNotNone(result)
            self.assertEqual((done["status"], result["producer_completion"]), ("failed", valid))
            lost = self.snapshot("no-result")
            self.run_cell()
            for summary in self.assert_ingest_accepts(2, [lost, self.snapshot("passed-after-no-result")]).values():
                self.assertEqual((summary["no_row_executions"], summary["final_outcomes"]), (1, {"PASS": 1}))
                self.assertEqual(summary["attempts"], {"2": 1}, "the pass shows the attempt before it")
        with self.subTest("withheld on RE, then a pass"):
            self.run_cell(FAKE_OUTCOME="HOST-INAPPLICABLE", HERMIT_E2E_ROUTE="re")
            withheld = self.snapshot("withheld")
            self.run_cell()
            for summary in self.assert_ingest_accepts(2, [withheld, self.snapshot("passed-after-re")]).values():
                self.assertEqual((summary["withheld_on_re_executions"], summary["final_outcomes"]), (1, {"PASS": 1}))
                self.assertEqual(summary["attempts"], {"1": 1}, "a withheld execution takes no attempt number")

    def test_control_5_an_unfinished_normalizer_leaves_nothing_ingest_accepts(self) -> None:
        bin_dir = self.tmp / "python-bin"
        write_exe(bin_dir / "python3", FAKE_PYTHON)
        write_exe(bin_dir / "mv", FAKE_MV)
        env = {"PATH": f"{bin_dir}:{self.tmp / 'image-bin'}:{os.environ['PATH']}", "REAL_PYTHON": sys.executable}
        artifacts = self.tmp / "tpx" / "artifacts"
        with self.subTest("the stand-ins alone change nothing"):
            done, result = self.run_cell(**env)
            self.assertIsNotNone(result)
            self.assertEqual(done["status"], "passed", done)
            self.assertEqual(result["producer_completion"], {"version": 1, "status": "valid", "reason": None})
            self.assert_ingest_accepts()
        # Each failure leaves result.json as cell.sh first wrote it: complete evidence, a
        # PASS outcome and no producer_completion, and no scratch copy behind.
        failures = [
            ("the normalizer crashes", "verdict normalizer exited 3", {"FAKE_NORMALIZER": "crash"}),
            ("the normalizer finishes, then crashes", "verdict normalizer exited 3",
             {"FAKE_NORMALIZER": "finish-then-crash"}),
            ("the normalizer finishes then crashes, and publication would fail too", "verdict normalizer exited 3",
             {"FAKE_NORMALIZER": "finish-then-crash", "FAKE_PUBLISHER": "crash", "FAKE_MV": "fail"}),
            ("publication crashes", "cannot publish the producer completion", {"FAKE_PUBLISHER": "crash"}),
            ("publication finishes its copy, then crashes", "cannot publish the producer completion",
             {"FAKE_PUBLISHER": "finish-then-crash"}),
            ("the move fails", "cannot publish the producer completion", {"FAKE_MV": "fail"}),
        ]
        for name, needle, knobs in failures:
            with self.subTest(name):
                result = self.assert_normalized_failure(needle, **env, **knobs)
                self.assertNotIn("producer_completion", result)
                self.assertTrue(result["evidence_complete"], result)
                self.assertEqual(result["outcome"], "PASS")
                self.assertEqual(sorted(p.name for p in (self.tmp / "tpx").iterdir()), ["annotations", "artifacts"])
                self.assert_ingest_refuses("without producer_completion")
        # A passing execution whose result.json lost, garbled or never had the completion.
        mutations = [
            ("no producer_completion", "without producer_completion",
             lambda r: r.pop("producer_completion")),
            ("a malformed one", "malformed producer_completion",
             lambda r: r.update(producer_completion="valid")),
            ("an extra field", "malformed producer_completion",
             lambda r: r["producer_completion"].update(extra=1)),
            ("a valid status with a reason", "malformed producer_completion",
             lambda r: r["producer_completion"].update(reason="x")),
            ("an unknown version", "producer_completion version 2",
             lambda r: r["producer_completion"].update(version=2)),
            ("a boolean version", "producer_completion version True",
             lambda r: r["producer_completion"].update(version=True)),
            ("a float version", "producer_completion version 1.0",
             lambda r: r["producer_completion"].update(version=1.0)),
            ("a string version", "producer_completion version '1'",
             lambda r: r["producer_completion"].update(version="1")),
            ("an unknown status", "malformed producer_completion",
             lambda r: r["producer_completion"].update(status="done")),
        ]
        for name, needle, mutate in mutations:
            with self.subTest(name):
                done, result = self.run_cell()
                self.assertIsNotNone(result)
                self.assertEqual(done["status"], "passed", done)
                self.assertTrue(result["evidence_complete"], "evidence_complete never stands in for it")
                mutate(result)
                (artifacts / "result.json").write_text(json.dumps(result))
                self.assert_ingest_refuses(needle)
        with self.subTest("no result.json"):
            self.run_cell()
            (artifacts / "result.json").unlink()
            self.assert_ingest_refuses("has no result.json")

    def test_a_diverged_cells_run_logs_come_back_through_ingest(self) -> None:
        # Run 2's log is over cell.sh's 256 KiB compression threshold, as a real DETLOG is.
        done, result = self.run_cell(FAKE_OUTCOME="FAIL", FAKE_VERDICT="diverged", FAKE_DETLOG_LINES="20000")
        self.assertIsNotNone(result)
        self.assertEqual(done["status"], "failed", done)
        artifacts = sorted(p.name for p in (self.tmp / "tpx" / "artifacts").iterdir())
        self.assertIn("cell__verify-logs__verify-1__run2_log_detlog.zst", artifacts)
        expected = {f"{result['run_id']}/verify-logs/verify-1/run{n}_log_detlog":
                    "".join(f"run {n} detlog line {i}\n" for i in range(20000)).encode() for n in (1, 2)}
        # As testx lists the execution, and as Buck leaves a local one in buck-out.
        fake = self.tmp / "testx"
        shutil.copytree(self.tmp / "tpx" / "artifacts", fake / "art" / "RUN.1.100")
        listing = [{"test_details": {"name": f"//ci/buck-e2e:cell - {CELL}", "id": 1}, "end_time": 100,
                    "artifacts": [{"name": n} for n in artifacts]}]
        (fake / "list-RUN.json").write_text(json.dumps({"results": {"test_results": listing}}))
        write_exe(self.tmp / "bin" / "testx", ingest_test.FAKE_TESTX)
        buck_out = self.tmp / "buck-out-test-execution"
        shutil.copytree(self.tmp / "tpx" / "artifacts", buck_out / "c" / "t" / "default" / "artifacts_directory")
        plan = self.tmp / "plan.json"
        plan.write_text(json.dumps({"cells": [{"test": TEST, "mode": MODE, "backend": BACKEND,
                                               "lane": "portable", "category": "cat"}]}))
        for route, local in (("remote", []), ("local", ["--local-artifacts", str(buck_out)])):
            with self.subTest(route):
                kept = self.tmp / route / "kept"
                proc = subprocess.run(
                    [sys.executable, str(CI / "buck-e2e" / "ingest.py"), "--plan", str(plan),
                     "--out", str(self.tmp / route / "import"), "--work", str(self.tmp / route / "work"),
                     *local, "--failed-verify-logs", str(kept), "RUN"],
                    capture_output=True, text=True, timeout=120,
                    env=dict(os.environ, TESTX=str(self.tmp / "bin" / "testx"), FAKE_TESTX_DIR=str(fake)))
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(json.loads(proc.stdout)["sources"], {"testx" if route == "remote" else "local": 1})
                files = {str(p.relative_to(kept)): p.read_bytes() for p in kept.rglob("*")
                         if p.is_file() and p.name != "index.jsonl"}
                self.assertEqual(files, expected)


class _Anything:
    """Stand-in for Buck builtins defs.bzl names at load time but these tests never call."""

    def __getattr__(self, _name: str) -> "_Anything":
        return self

    def __call__(self, *_args, **_kwargs) -> "_Anything":
        return self


def _defs_load(module: str, *symbols: str, **aliases: str) -> None:
    """Stand-in for defs.bzl's one load. Any other load is a defs.bzl change
    these evaluators have not been taught, so fail here rather than exec past it."""
    requested = set(symbols) | set(aliases.values())
    if module != "@fbcode_macros//build_defs:native_rules.bzl" or not requested <= {"buck_sh_test"}:
        raise AssertionError(f"unexpected load in defs.bzl: {module!r} {sorted(requested)}")


def defs_source() -> str:
    """defs.bzl's text."""
    return DEFS.read_text()


def evaluate_cells(routing: str, pmu_on_re: str | None = "true", cpuid_on_re: str | None = None,
                   *, plan: dict | None = None, stock_runner: bool = False,
                   **cells_kwargs) -> dict[str, dict]:
    """Runs defs.bzl's hermit_e2e_cells over the real plan, or PLAN if given; returns each
    target's attrs by name.

    pmu_on_re=None or cpuid_on_re=None leaves that key unset, so defs.bzl's own
    default applies; any other value is supplied as -c hermit_e2e.<key>. The
    stand-in rule only captures target kwargs: _cell_test_impl never runs here, so
    executor properties are checked through those kwargs, not an executed executor.
    """
    targets: dict[str, dict] = {}
    rule_calls = []

    def rule(impl, attrs):
        rule_calls.append(impl.__name__)
        if impl.__name__ == "_cell_test_impl":
            return lambda **kwargs: targets.__setitem__(kwargs["name"], kwargs)
        return _Anything()

    config = {("hermit_e2e", "routing"): routing,
              ("hermit_e2e", "stock_runner"): "true" if stock_runner else "false"}
    if pmu_on_re is not None:
        config[("hermit_e2e", "pmu_on_re")] = pmu_on_re
    if cpuid_on_re is not None:
        config[("hermit_e2e", "cpuid_on_re")] = cpuid_on_re
    namespace: dict[str, Any] = {
        "rule": rule,
        "attrs": _Anything(),
        "load": _defs_load,
        "buck_sh_test": lambda **kwargs: targets.__setitem__(kwargs["name"], kwargs),
        "read_root_config": lambda section, key, default=None: config.get((section, key), default),
        "native": _Anything(),
        "fail": _starlark_fail,
    }
    exec(compile(defs_source(), str(DEFS), "exec"), namespace)
    assert "_cell_test_impl" in rule_calls, rule_calls
    namespace["hermit_e2e_cells"](plan if plan is not None else json.loads(PLAN.read_text()),
                                  json.loads(RE_EXCLUSIONS.read_text()), **cells_kwargs)
    return targets


def load_defs() -> tuple[dict, list[str]]:
    """Execs defs.bzl with Buck stand-ins; returns (namespace, cell rule attr names)."""
    attr_names: list[str] = []

    def rule(impl, attrs):
        if impl.__name__ == "_cell_test_impl":
            attr_names.extend(attrs)
        return _Anything()

    namespace: dict[str, Any] = {
        "rule": rule,
        "attrs": _Anything(),
        "load": _defs_load,
        "buck_sh_test": _Anything(),
        "read_root_config": lambda section, key, default=None: default,
        "native": _Anything(),
    }
    exec(compile(defs_source(), str(DEFS), "exec"), namespace)
    return namespace, attr_names


class StarlarkFail(Exception):
    """Starlark's fail() in defs.bzl, under evaluate_cells."""


def _starlark_fail(message: str) -> None:
    raise StarlarkFail(message)


def cell_slug(cell: dict) -> str:
    return "{}-{}-{}".format(cell["test"].replace("/", "-"), cell["mode"], cell["backend"])


class ChildStateTest(unittest.TestCase):
    """child_state fails closed: only a missing /proc entry means the child is gone, and a
    different start time means another process."""

    def setUp(self) -> None:
        self.proc = Path(tempfile.mkdtemp(prefix="child-state-test."))
        self.addCleanup(shutil.rmtree, self.proc, True)

    def write_stat(self, state: str, started: str) -> None:
        # Fields after the command: the state is field 3, the start time field 22.
        fields = [state] + ["0"] * 18 + [started] + ["0"] * 20
        (self.proc / "4242").mkdir()
        (self.proc / "4242" / "stat").write_text("4242 (sleep) " + " ".join(fields) + "\n")

    def test_a_missing_entry_is_gone(self) -> None:
        self.assertIsNone(child_state(4242, "7", self.proc))

    def test_an_entry_that_cannot_be_read_raises(self) -> None:
        # A directory where the stat file belongs: reading it fails with EISDIR, an error
        # other than a missing entry, which must not pass for a death.
        (self.proc / "4242" / "stat").mkdir(parents=True)
        with self.assertRaises(IsADirectoryError):
            child_state(4242, "7", self.proc)

    def test_the_state_of_the_same_process_and_none_for_another(self) -> None:
        self.write_stat("S", "7")
        self.assertEqual(child_state(4242, "7", self.proc), "S")
        self.assertIsNone(child_state(4242, "8", self.proc), "a later process with the same pid")


class RequireHostCapsTest(unittest.TestCase):
    """hermit_e2e_cells(require_host_caps=True) sets cell.sh's HERMIT_E2E_REQUIRE_HOST_CAPS=1
    on exactly the local cells; by default no cell carries it."""

    def test_only_local_cells_carry_the_flag_when_required(self) -> None:
        # cpuid_on_re=true is the configuration that routes some cells to RE (by default
        # every cell is local), so both routes are checked.
        targets = evaluate_cells("hybrid", "true", "true", require_host_caps=True)
        routes = {t["route"] for t in targets.values()}
        self.assertEqual(routes, {"local", "re"})
        for target in targets.values():
            expected = "1" if target["route"] == "local" else None
            self.assertEqual(target["env"].get("HERMIT_E2E_REQUIRE_HOST_CAPS"), expected, target["name"])

    def test_no_cell_carries_the_flag_by_default(self) -> None:
        for routing in ("hybrid", "local"):
            for target in evaluate_cells(routing).values():
                self.assertNotIn("HERMIT_E2E_REQUIRE_HOST_CAPS", target["env"], target["name"])

    def test_a_capability_list_flags_only_local_cells_needing_only_those(self) -> None:
        # cell.sh's flag fails a withheld cell whichever capability withheld it, so
        # require_host_caps_for flags a local cell only when every capability it
        # requires is listed.
        plan = {cell_slug(c): c for c in json.loads(PLAN.read_text())["cells"]}
        for required in (["kvm"], ["cpuid-faulting"], ["cpuid-faulting", "kvm"]):
            targets = evaluate_cells("hybrid", "true", "true", require_host_caps_for=required)
            flagged = 0
            for name, target in targets.items():
                caps = plan[name].get("requires_host_capabilities") or []
                expected = "1" if (target["route"] == "local" and caps
                                   and all(c in required for c in caps)) else None
                self.assertEqual(target["env"].get("HERMIT_E2E_REQUIRE_HOST_CAPS"), expected,
                                 (required, name))
                flagged += expected == "1"
            self.assertGreater(flagged, 0, required)

    def test_a_list_is_never_read_as_the_bool(self) -> None:
        # A list passed to require_host_caps would read as True and flag every local
        # cell; it is refused instead, as are an unknown capability and both at once.
        cases: tuple[dict[str, Any], ...] = ({"require_host_caps": ["kvm"]},
                                             {"require_host_caps_for": ["kvmm"]},
                                             {"require_host_caps": True, "require_host_caps_for": ["kvm"]})
        for kwargs in cases:
            with self.assertRaises(StarlarkFail, msg=kwargs):
                evaluate_cells("hybrid", **kwargs)


class ContainerChoiceTest(unittest.TestCase):
    plan = json.loads(PLAN.read_text())["cells"]

    def slug(self, cell: dict) -> str:
        return "{}-{}-{}".format(cell["test"].replace("/", "-"), cell["mode"], cell["backend"])

    def check(self, routing: str) -> dict[str, dict]:
        targets = evaluate_cells(routing)
        self.assertEqual(len(targets), len(self.plan))
        for cell in self.plan:
            target = targets[self.slug(cell)]
            env, labels = target["env"], target["labels"]
            # cell.sh grants the CPU-scan marker from this variable, while the
            # rule's `route` picks the executor; they must name the same route.
            self.assertEqual(env["HERMIT_E2E_ROUTE"], target["route"], target["name"])
            expected = target["route"] == "local" and (
                cell["lane"] == "privileged"
                or cell.get("category") == "compat"
                or cell.get("category") == "system-utils"
                or cell["test"] == "c-programs/environment-and-workdir")
            self.assertEqual(env["HERMIT_E2E_CONTAINER"], "pinned-root" if expected else "", target["name"])
            self.assertEqual(bool(env["HERMIT_E2E_CONTAINER_REASON"]), expected, target["name"])
            self.assertEqual("hermit_e2e_container_pinned_root" in labels, expected, target["name"])
        return targets

    def containerized(self, targets: dict[str, dict]) -> set[str]:
        return {n for n, t in targets.items() if t["env"]["HERMIT_E2E_CONTAINER"] == "pinned-root"}

    def test_hybrid(self) -> None:
        targets = self.check("hybrid")
        chosen = self.containerized(targets)
        privileged = {self.slug(c) for c in self.plan if c["lane"] == "privileged"}
        self.assertTrue(privileged, "the plan has privileged-lane cells")
        self.assertLessEqual(privileged, chosen)
        self.assertIn("c-programs-environment-and-workdir-custom-ptrace", chosen)
        self.assertIn("c-programs-environment-and-workdir-verify-ptrace", chosen)
        # DBT left core with the third-party split (2026-11-02): its cells, and the
        # container/route checks this test made of them, belong to the external
        # DynamoRIO owner, so the core plan has none.
        self.assertFalse([c for c in self.plan if c["backend"] == "dbt"])
        # The test's KVM verify cell (enabled 2026-10-08) also runs locally, so it gets the
        # same pinned-root /test workdir its guest asserts, and so do its in-guest LiteInst
        # verify cells (liteinst and in-guest-trap, enabled the same day).
        compat = {self.slug(c) for c in self.plan if c.get("category") == "compat"}
        self.assertTrue(compat, "the plan has compat-lane cells")
        system_utils = {self.slug(c) for c in self.plan if c.get("category") == "system-utils"}
        self.assertTrue(system_utils, "the plan has system-utils cells")
        self.assertEqual(chosen, privileged | compat | system_utils | {"c-programs-environment-and-workdir-custom-ptrace",
                                               "c-programs-environment-and-workdir-verify-ptrace",
                                               "c-programs-environment-and-workdir-verify-kvm",
                                               "c-programs-environment-and-workdir-verify-liteinst",
                                               "c-programs-environment-and-workdir-verify-in-guest-trap",
                                               "c-programs-environment-and-workdir-replay-ptrace"})

    def test_local(self) -> None:
        chosen = self.containerized(self.check("local"))
        # check() pins each cell's container to its local route; the plan's
        # privileged cells are among those it containerizes. (The DBT cells
        # this test also checked left core with DBT in the third-party split.)
        privileged = {self.slug(c) for c in self.plan if c["lane"] == "privileged"}
        self.assertTrue(privileged)
        self.assertLessEqual(privileged, chosen)
        self.assertFalse([c for c in self.plan if c["backend"] == "dbt"])


class GuestImageCategoriesTest(unittest.TestCase):
    """guest_image_categories is inert unless a consumer opts a category in.
    Opting system-utils in un-containers its non-privileged ptrace cells
    and sets HERMIT_E2E_GUEST_IMAGE so cell.sh points them at the bundle's
    guest image (and refuses by failed record when none ships). Base-vs-head
    off-mode identity is ci/check_buck_e2e_seam_identity.py's job."""

    plan = json.loads(PLAN.read_text())["cells"]

    def project(self, targets: dict[str, dict]) -> dict[str, tuple]:
        return {
            name: (tuple(target.get("args") or ()), dict(target.get("env") or {}),
                   tuple(target.get("labels") or ()), target.get("route"))
            for name, target in targets.items()
        }

    def test_only_the_listed_categorys_ptrace_cells_change(self) -> None:
        off = self.project(evaluate_cells("local"))
        on = self.project(evaluate_cells(
            "local", guest_image_categories=["system-utils"]))
        self.assertEqual(set(off), set(on))
        changed = {name for name in off if off[name] != on[name]}
        expected = {
            cell_slug(cell) for cell in self.plan
            if cell.get("category") == "system-utils" and cell["backend"] == "ptrace"
            and cell.get("lane") != "privileged"}
        self.assertTrue(expected, "the plan has system-utils ptrace cells")
        self.assertEqual(changed, expected)
        for name in expected:
            env = on[name][1]
            self.assertEqual(env["HERMIT_E2E_CONTAINER"], "", name)
            self.assertEqual(env["HERMIT_E2E_GUEST_IMAGE"], "mini-crypto", name)
            self.assertIn("guest image", env["HERMIT_E2E_CONTAINER_REASON"], name)
            self.assertNotIn("hermit_e2e_container_pinned_root", on[name][2], name)


class DirectV2Test(unittest.TestCase):
    """Data-handling and determinism-stress verify and chaos cells carry
    the direct decision on both backends, and replay never does."""

    plan = json.loads(PLAN.read_text())["cells"]

    def test_exactly_the_named_cells_run_direct(self) -> None:
        targets = evaluate_cells("local")
        direct = {name for name, t in targets.items()
                  if (t.get("env") or {}).get("HERMIT_E2E_V2_DIRECT") == "1"}
        expected = {
            cell_slug(c) for c in self.plan
            if c.get("category") in ("data-handling", "determinism-stress")
            and c["mode"] in ("verify", "chaos")
            and c["backend"] in ("kvm", "ptrace")
            and c.get("lane") != "privileged"}
        self.assertTrue(expected)
        self.assertEqual(direct, expected)


class ParityRouteTest(unittest.TestCase):
    """Backend parity credits a candidate verify cell against its test's ptrace verify cell
    only when both ran on one route and container (ci/manifest-plan/src/parity.rs
    shares_route), so each pair must be routed alike."""

    # Every routing configuration defs.bzl accepts with cpuid_on_re at its default
    # (off): hybrid with the PMU allowed on RE or not (-c hermit_e2e.pmu_on_re), and
    # all-local. Each tuple is (routing, pmu_on_re[, cpuid_on_re]) for evaluate_cells.
    CONFIGS: tuple[tuple[str, str], ...] = (("hybrid", "true"), ("hybrid", "false"), ("local", "true"))
    # The same configurations with -c hermit_e2e.cpuid_on_re=true.
    CPUID_ON_CONFIGS: tuple[tuple[str, str, str], ...] = (("hybrid", "true", "true"), ("hybrid", "false", "true"), ("local", "true", "true"))

    def routes(self, routing: tuple[str, str] | tuple[str, str, str]) -> dict[tuple[str, str], tuple[str, str]]:
        targets = evaluate_cells(*routing)
        return {(t["args"][0], t["args"][2]): (t["route"], t["env"]["HERMIT_E2E_CONTAINER"])
                for t in targets.values() if t["args"][1] == "verify"}

    def test_every_kvm_cells_ptrace_reference_shares_its_route(self) -> None:
        for routing in self.CONFIGS + self.CPUID_ON_CONFIGS:
            routes = self.routes(routing)
            kvm = sorted(test for test, backend in routes if backend == "kvm")
            self.assertGreater(len(kvm), 250, routing)
            for test in kvm:
                if (test, "ptrace") in routes:
                    self.assertEqual(routes[(test, "ptrace")], routes[(test, "kvm")], (routing, test))

    def test_every_sabre_cell_shares_its_references_route(self) -> None:
        # Moving a reference to the kvm cell's route must not leave the test's sabre cell,
        # compared with the same reference, on another route.
        for routing in self.CONFIGS + self.CPUID_ON_CONFIGS:
            routes = self.routes(routing)
            sabre = sorted(test for test, backend in routes if backend == "sabre")
            # SaBRe is archived (ci/manifest-plan/src/archived.rs): its cells left
            # per-commit validation for the nightly sweep, so no Buck cell remains.
            self.assertEqual(len(sabre), 0, routing)
            for test in sabre:
                if (test, "ptrace") in routes:
                    self.assertEqual(routes[(test, "sabre")], routes[(test, "ptrace")], (routing, test))

    def test_every_dbt_cell_shares_its_references_route(self) -> None:
        # A DBT verify cell is compared with its test's ptrace verify cell like any other
        # candidate, so it runs on that cell's route and container, local or RE.
        for routing in self.CONFIGS + self.CPUID_ON_CONFIGS:
            routes = self.routes(routing)
            dbt = sorted(test for test, backend in routes if backend == "dbt")
            # DBT left core with the third-party split (2026-11-02): its cells
            # belong to the external DynamoRIO owner, so no Buck cell remains.
            self.assertEqual(len(dbt), 0, routing)
            for test in dbt:
                if (test, "ptrace") in routes:
                    self.assertEqual(routes[(test, "dbt")], routes[(test, "ptrace")], (routing, test))

    def test_every_in_guest_cells_ptrace_reference_shares_its_route(self) -> None:
        # With cpuid_on_re off (CONFIGS) a liteinst or in-guest-trap verify cell always
        # runs locally (InGuestRouteTest), so its ptrace reference must run there too,
        # or parity never credits the pair. With the switch on the moved pairs split
        # on purpose; the next test pins that split instead of this equality.
        for routing in self.CONFIGS:
            routes = self.routes(routing)
            for backend in IN_GUEST_BACKENDS:
                tests = sorted(test for test, b in routes if b == backend)
                self.assertGreater(len(tests), 250, (routing, backend))
                for test in tests:
                    if (test, "ptrace") in routes:
                        self.assertEqual(routes[(test, "ptrace")], routes[(test, backend)],
                                         (routing, backend, test))

    def test_cpuid_on_splits_moved_in_guest_pairs_from_their_local_reference(self) -> None:
        # With cpuid_on_re on, a moved in-guest verify cell runs on RE while its ptrace
        # reference stays local (HOST_LEVEL), so parity.rs shares_route gives the pair
        # no clean credit until RE guarantees an exact branch counter. The pairs that
        # did not move still share their reference's route.
        routes = self.routes(("hybrid", "true", "true"))
        moved = 0
        for backend in IN_GUEST_BACKENDS:
            tests = sorted(test for test, b in routes if b == backend)
            self.assertGreater(len(tests), 250, backend)
            for test in tests:
                if routes[(test, backend)][0] == "re":
                    moved += 1
                    if (test, "ptrace") in routes:
                        self.assertEqual(routes[(test, "ptrace")][0], "local", (backend, test))
                elif (test, "ptrace") in routes:
                    self.assertEqual(routes[(test, "ptrace")], routes[(test, backend)],
                                     (backend, test))
        self.assertEqual(moved, 523)


# The two backends that run the in-guest LiteInst runtime.
IN_GUEST_BACKENDS = ("liteinst", "in-guest-trap")


class InGuestRouteTest(unittest.TestCase):
    """The in-guest LiteInst runtime (liteinst and in-guest-trap) arms CPUID faulting before
    the guest's first instruction and refuses to start without it, and RE workers may lack
    it: a validate of d60c6e78 sent 251 cells of each backend to RE, and every one that
    landed on a worker without CPUID faulting failed (exit 125 for liteinst, refusal 122 for
    in-guest-trap). Each such plan row names cpuid-faulting, so _route keeps it local."""

    plan = json.loads(PLAN.read_text())["cells"]

    def test_every_in_guest_plan_row_needs_cpuid_faulting(self) -> None:
        rows = [c for c in self.plan if c["backend"] in IN_GUEST_BACKENDS]
        self.assertGreater(len(rows), 500)
        for row in rows:
            self.assertIn("cpuid-faulting", row.get("requires_host_capabilities", []), row)

    def test_every_in_guest_cell_runs_locally_under_every_config(self) -> None:
        # ParityRouteTest.CONFIGS leaves cpuid_on_re at its default (off), which is
        # the scope of this all-local assertion; CpuidOnReRouteTest covers the
        # switch on, which moves the eligible in-guest verify cells to RE whatever
        # pmu_on_re. With the switch on but routing local, every in-guest cell still
        # runs locally, so that config is in scope here too.
        for routing in ParityRouteTest.CONFIGS + (("local", "true", "true"),):
            targets = evaluate_cells(*routing)
            for backend in IN_GUEST_BACKENDS:
                cells = [t for t in targets.values() if t["args"][2] == backend]
                self.assertGreater(len(cells), 250, (routing, backend))
                remote = sorted(t["name"] for t in cells if t["route"] != "local")
                self.assertEqual(remote, [], (routing, backend))


class HostLevelRouteTest(unittest.TestCase):
    """A ptrace or e9patch verify cell runs at its host's strictness level: strict only
    where the host has CPUID faulting and an exact retired-branch counter. RE workers
    guarantee neither, and in 8fc35521's validation 5 of the 17 ptrace verify cells that
    ran on RE ran relaxed (--no-virtualize-cpuid --max-timeslice=disabled), so _route
    keeps every such cell on the validation host."""

    def test_every_host_level_verify_cell_runs_locally_under_every_config(self) -> None:
        # cpuid_on_re never moves a ptrace or e9patch cell, so the cpuid-on
        # configurations are in scope for this all-local assertion too.
        for routing in ParityRouteTest.CONFIGS + ParityRouteTest.CPUID_ON_CONFIGS:
            targets = evaluate_cells(*routing)
            cells = [t for t in targets.values()
                     if t["args"][1] == "verify" and t["args"][2] in ("ptrace", "e9patch")]
            self.assertGreater(len(cells), 500, routing)
            remote = sorted(t["name"] for t in cells if t["route"] != "local")
            self.assertEqual(remote, [], routing)


class CpuidOnReRouteTest(unittest.TestCase):
    """-c hermit_e2e.cpuid_on_re=true lets an in-guest (liteinst, in-guest-trap) verify
    cell that needs only cpuid-faulting run on an RE worker advertising
    cpuid_faulting=true, through every later _route veto. evaluate_cells captures
    target kwargs only (_cell_test_impl never runs), so the executor properties are
    checked as the re_properties, route, labels and route-reason kwargs, not as an
    executed executor."""

    plan = json.loads(PLAN.read_text())["cells"]

    def slug(self, cell: dict) -> str:
        return "{}-{}-{}".format(cell["test"].replace("/", "-"), cell["mode"], cell["backend"])

    def candidate_cells(self) -> list[dict]:
        return [c for c in self.plan if c["backend"] in IN_GUEST_BACKENDS and c["mode"] == "verify"
                and "cpuid-faulting" in (c.get("requires_host_capabilities") or [])
                and "kvm" not in (c.get("requires_host_capabilities") or [])]

    def expected_re_slugs(self) -> set[str]:
        # The candidates that also clear every later veto, derived from the plan rows
        # and defs.bzl's own veto data; the PMU veto never applies (the in-guest
        # backends arm no preemption timer), and the parity-reference veto moves
        # ptrace cells only.
        defs, _ = load_defs()
        re_exclusions = json.loads(RE_EXCLUSIONS.read_text())["tests"]
        expected = set()
        for cell in self.candidate_cells():
            if cell.get("category") in ("compat", "system-utils"):
                continue
            if cell["lane"] == "privileged":
                continue
            if any(t in defs["RE_MISSING_TOOLS"] for t in cell.get("requires", [])):
                continue
            if "{}/{}".format(cell["test"], cell["mode"]) in defs["PINNED_ROOT_ONLY"]:
                continue
            if cell["test"] in defs["LOCAL_TESTS"] or cell["test"] in re_exclusions:
                continue
            if cell["backend"] in defs["HOST_LEVEL_BACKENDS"]:
                continue
            expected.add(self.slug(cell))
        return expected

    def assert_no_re_and_no_cpuid_property(self, targets: dict[str, dict], config) -> None:
        remote = sorted(n for n, t in targets.items() if t["route"] == "re")
        self.assertEqual(remote, [], config)
        for name, target in targets.items():
            self.assertEqual(target.get("re_properties"), {}, (config, name))
            self.assertNotIn("hermit_e2e_re_cpuid_faulting", target["labels"], (config, name))

    def test_cell_rule_declares_re_properties(self) -> None:
        _, attr_names = load_defs()
        self.assertIn("re_properties", attr_names)

    def test_cpuid_off_is_todays_routing_and_carries_no_cpuid_property(self) -> None:
        # Unset exercises defs.bzl's default; explicit "false" must agree with it. At
        # the current plan every cell runs locally under either.
        configs: tuple[tuple[str, str] | tuple[str, str, str], ...] = (("hybrid", "true"), ("hybrid", "true", "false"), ("hybrid", "false", "false"))
        for config in configs:
            self.assert_no_re_and_no_cpuid_property(evaluate_cells(*config), config)

    def test_cpuid_on_moves_the_same_cells_whatever_pmu_on_re(self) -> None:
        # The in-guest backends arm no preemption timer, so pmu_armed does not count
        # their cells and pmu_on_re, unset or false, holds none of the 523 back: the
        # cpuid opt-in alone moves them, with the RE properties and labels they get
        # under pmu_on_re=true (test_cpuid_on_moves_exactly_the_eligible_in_guest_verify_cells).
        opted_in = evaluate_cells("hybrid", "true", "true")
        expected = self.expected_re_slugs()
        self.assertEqual(len(expected), 523)
        for pmu_on_re in (None, "false"):
            config = ("hybrid", pmu_on_re, "true")
            targets = evaluate_cells(*config)
            self.assertEqual(set(targets), set(opted_in), config)
            self.assertEqual({n for n, t in targets.items() if t["route"] == "re"}, expected, config)
            for name, target in targets.items():
                self.assertEqual(
                    (target["route"], target.get("re_properties"), sorted(target["labels"])),
                    (opted_in[name]["route"], opted_in[name].get("re_properties"),
                     sorted(opted_in[name]["labels"])),
                    (config, name),
                )

    def test_cpuid_on_with_routing_local_routes_nothing_to_re(self) -> None:
        expected = self.expected_re_slugs()
        self.assertEqual(len(expected), 523)
        for pmu_on_re in ("true", None):
            config = ("local", pmu_on_re, "true")
            targets = evaluate_cells(*config)
            self.assert_no_re_and_no_cpuid_property(targets, config)
            # The forced-local override must not keep _route's RE audit reason: the
            # cells that would run on RE under hybrid run here, and say so.
            for name, target in targets.items():
                self.assertNotIn("routes to RE", target["env"]["HERMIT_E2E_ROUTE_REASON"], (config, name))
            for name in sorted(expected):
                self.assertEqual(
                    targets[name]["env"]["HERMIT_E2E_ROUTE_REASON"],
                    "needs host capability cpuid-faulting; runs locally under -c hermit_e2e.routing=local",
                    (config, name),
                )

    def test_cpuid_on_moves_exactly_the_eligible_in_guest_verify_cells(self) -> None:
        targets = evaluate_cells("hybrid", "true", "true")
        expected = self.expected_re_slugs()
        self.assertEqual(len(expected), 523, "derived RE set at the current plan")
        # 471 since c-programs/pty-gptpeer was selected in-guest on 2026-12-27:
        # its liteinst and in-guest-trap verify cells are the whole difference
        # from the 469 before it, and the compat cells the same change added
        # don't count here, because the category veto drops them.
        # 473 since D141887729 added c-programs/directory-exec-inherit on
        # 2027-01-01: comparing this derived set at c8577d8c2e60's parent
        # and at c8577d8c2e60, its liteinst and in-guest-trap verify cells
        # are the whole difference, with nothing removed.
        # 471 since c-programs/scm-rights-received-anon-inodes left both
        # in-guest backends on 2027-01-02: its two verify cells are the whole
        # difference.
        # 515 since 22 programs that start another one were selected in-guest on
        # 2027-01-02, two verify cells each, with nothing removed.
        # 523 since four more of them, the other language runtimes: the system
        # tools and the compat cells selected with them don't count here.
        self.assertTrue(
            {"c-programs-pty-gptpeer-verify-liteinst",
             "c-programs-pty-gptpeer-verify-in-guest-trap",
             "c-programs-directory-exec-inherit-verify-liteinst",
             "c-programs-directory-exec-inherit-verify-in-guest-trap"} <= expected)
        remote = {n for n, t in targets.items() if t["route"] == "re"}
        self.assertEqual(remote, expected)
        self.assertEqual(len(remote), 523)
        by_slug = {self.slug(c): c for c in self.plan}
        for name, target in targets.items():
            cell = by_slug[name]
            self.assertEqual(target["env"]["HERMIT_E2E_ROUTE"], target["route"], name)
            if name in expected:
                self.assertIn(cell["backend"], IN_GUEST_BACKENDS, name)
                self.assertEqual(cell["mode"], "verify", name)
                self.assertEqual(target.get("re_properties"), {"cpuid_faulting": "true"}, name)
                self.assertIn("hermit_e2e_re_cpuid_faulting", target["labels"], name)
                reason = target["env"]["HERMIT_E2E_ROUTE_REASON"]
                self.assertIn("cpuid-faulting", reason, name)
                self.assertIn("cpuid_faulting=true", reason, name)
            else:
                self.assertEqual(target.get("re_properties"), {}, name)
                self.assertNotIn("hermit_e2e_re_cpuid_faulting", target["labels"], name)
                if target["route"] == "re":
                    self.assertEqual(target["env"]["HERMIT_E2E_ROUTE_REASON"], "", name)
        self.assertFalse([n for n in remote if by_slug[n]["backend"] in ("ptrace", "kvm")])
        defs, _ = load_defs()
        subsets = {
            "compat": [c for c in self.candidate_cells() if c.get("category") == "compat"],
            "system-utils": [c for c in self.candidate_cells() if c.get("category") == "system-utils"],
            "privileged": [c for c in self.candidate_cells() if c["lane"] == "privileged"],
            "pinned-root-only": [c for c in self.candidate_cells()
                                 if "{}/{}".format(c["test"], c["mode"]) in defs["PINNED_ROOT_ONLY"]],
        }
        for label, cells in subsets.items():
            self.assertTrue(cells, label)
            for cell in cells:
                self.assertEqual(targets[self.slug(cell)]["route"], "local", (label, cell))
        dual = targets["c-programs-cpuid-probe-verify-kvm"]
        self.assertEqual(dual["route"], "local")
        self.assertEqual(dual.get("re_properties"), {})
        self.assertNotIn("hermit_e2e_re_cpuid_faulting", dual["labels"])


class PmuOnReDefaultTest(unittest.TestCase):
    """With -c hermit_e2e.pmu_on_re unset, a PMU-armed cell stays off RE: RE guarantees no
    exact retired-branch counter, and its AMD EPYC 9D64 workers fail Reverie's PMU
    validation (AmdSpecLockMapShouldBeDisabled). pmu_armed() counts the backends whose
    strict run arms the PMU preemption timer, as ci/manifest-plan/src/runner.rs
    strict_run_arms_the_preemption_timer names them; the liteinst and in-guest-trap
    cells arm none, so -c hermit_e2e.cpuid_on_re=true alone moves their verify cells."""

    def routes(self, *config) -> dict[str, str]:
        return {name: target["route"] for name, target in evaluate_cells(*config).items()}

    def test_an_unset_pmu_on_re_routes_like_false(self) -> None:
        # The cpuid opt-in alone moves the 523 eligible in-guest verify cells
        # (CpuidOnReRouteTest), which arm no preemption timer, and pmu_on_re changes
        # nothing more at the current plan: every PMU-armed cell meets an earlier local
        # rule. So unset, false and true route alike here, and this test cannot tell a
        # default of false from one of true:
        # test_the_default_keeps_a_synthetic_re_eligible_pmu_armed_cell_local is the pin
        # for the pmu_on_re default.
        for cpuid_on_re, moved in ((None, 0), ("true", 523)):
            unset = self.routes("hybrid", None, cpuid_on_re)
            self.assertEqual(unset, self.routes("hybrid", "false", cpuid_on_re), cpuid_on_re)
            self.assertEqual(len([n for n, route in unset.items() if route == "re"]), moved,
                             cpuid_on_re)
            self.assertEqual(unset, self.routes("hybrid", "true", cpuid_on_re), cpuid_on_re)

    def test_the_default_keeps_a_synthetic_re_eligible_pmu_armed_cell_local(self) -> None:
        # The default seen without the in-guest cells: a plan whose one cell is a ptrace
        # replay cell that no earlier rule keeps local (a real row, minus its host
        # capability), evaluated through hermit_e2e_cells with the key unset.
        real = json.loads(PLAN.read_text())
        row = next(c for c in real["cells"] if c["backend"] == "ptrace" and c["mode"] == "replay")
        cell = {k: v for k, v in row.items() if k != "requires_host_capabilities"}
        cell.update(test="c-programs/synthetic-pmu-armed", category="c-programs", lane="portable")
        plan = dict(real, cells=[cell])
        name = cell_slug(cell)
        unset = evaluate_cells("hybrid", None, plan=plan)[name]
        self.assertEqual(unset["route"], "local")
        self.assertEqual(unset["env"]["HERMIT_E2E_ROUTE_REASON"],
                         "arms the PMU, and RE guarantees no exact branch counter "
                         "(-c hermit_e2e.pmu_on_re=true opts in)")
        self.assertEqual(evaluate_cells("hybrid", "true", plan=plan)[name]["route"], "re")

    def test_an_in_guest_cell_needs_only_the_cpuid_opt_in(self) -> None:
        # Under the cpuid opt-in with pmu_on_re unset, no in-guest cell is held back by
        # the PMU: it arms no preemption timer. The 523 eligible verify cells route to RE
        # on the cpuid reason.
        targets = evaluate_cells("hybrid", None, "true")
        held = [n for n, t in targets.items() if t["args"][2] in IN_GUEST_BACKENDS
                and "pmu" in t["env"]["HERMIT_E2E_ROUTE_REASON"]]
        self.assertEqual(held, [])
        moved = [n for n, t in targets.items() if t["args"][2] in IN_GUEST_BACKENDS
                 and t["route"] == "re"]
        self.assertEqual(len(moved), 523)
        self.assertEqual(
            {targets[n]["env"]["HERMIT_E2E_ROUTE_REASON"] for n in moved},
            {"needs host capability cpuid-faulting; routes to RE workers advertising "
             "cpuid_faulting=true under -c hermit_e2e.cpuid_on_re=true"},
        )

    def test_the_pmu_veto_keeps_an_otherwise_re_eligible_cell_local(self) -> None:
        # A ptrace replay cell that no earlier rule keeps local (every such plan row
        # today names cpuid-faulting, which does), so only the PMU veto decides.
        defs, _ = load_defs()
        cell = {"test": "synthetic/pmu-armed", "mode": "replay", "backend": "ptrace",
                "category": "c-programs", "lane": "portable", "requires": ["linux", "x86_64"]}
        self.assertTrue(defs["pmu_armed"](cell))
        self.assertEqual(
            defs["_route"](cell, False, False, {}, {}),
            ("local", "arms the PMU, and RE guarantees no exact branch counter "
                      "(-c hermit_e2e.pmu_on_re=true opts in)"),
        )
        self.assertEqual(defs["_route"](cell, True, False, {}, {}), ("re", ""))
        for backend in IN_GUEST_BACKENDS:
            self.assertFalse(defs["pmu_armed"](dict(cell, backend=backend)), backend)

    def test_the_pmu_timer_backends_are_the_runners(self) -> None:
        # pmu_armed's backend list is the runner's: the backends whose strict run arms
        # the PMU preemption timer (ci/manifest-plan/src/runner.rs).
        defs, _ = load_defs()
        runner = (CI / "manifest-plan" / "src" / "runner.rs").read_text()
        match = re.search(
            r"fn strict_run_arms_the_preemption_timer\(backend: &str\) -> bool \{\s*"
            r"matches!\(backend, ([^)]*)\)",
            runner,
        )
        self.assertIsNotNone(match, "runner.rs strict_run_arms_the_preemption_timer")
        backends = sorted(part.strip().strip('"') for part in match.group(1).split("|"))
        self.assertEqual(sorted(defs["PMU_TIMER_BACKENDS"]), backends)


    def test_no_cell_carries_a_label_that_picks_another_ci_job(self) -> None:
        # CI reads "heavyweight" as job selection: on 2026-12-26 it moved
        # these cells to hosts many of them can't run on. Read the labels the
        # rule really gets, in every routing, stock twins included.
        for routing in ("local", "hybrid"):
            targets = evaluate_cells(routing, stock_runner=True)
            self.assertTrue(any(name.endswith("-stock") for name in targets))
            for name, target in targets.items():
                picked = [label for label in target.get("labels", []) if label.startswith("heavyweight")]
                self.assertEqual(picked, [], name)
                if name.endswith("-stock"):
                    self.assertIn("hermit_e2e_route_local", target["labels"], name)


if __name__ == "__main__":
    unittest.main()
