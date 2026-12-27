# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

"""Small regression tests for nightly append-only publication handoffs."""

import copy
import gzip
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / ".github/scripts/publish-compatibility-site.py"
PINS = ROOT / ".github/compatibility-site-releases.json"
REPOSITORY_LOCATION_VARIABLES = (
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
)


class NightlyRegistryTests(unittest.TestCase):
    def setUp(self):
        # Git exports its repository-location variables to hooks and `git
        # rebase --exec` steps, and they override `git -C` and the working
        # directory. Every repository these tests touch is named explicitly;
        # with them inherited, the fixture's `git init` would rewrite the
        # caller's repository (https://github.com/rrnewton/hermit/issues/3362).
        scrubbed = mock.patch.dict(os.environ)
        scrubbed.start()
        self.addCleanup(scrubbed.stop)
        for name in REPOSITORY_LOCATION_VARIABLES:
            os.environ.pop(name, None)

    def test_previous_publication_cannot_be_dropped_or_rewritten(self):
        baseline = json.loads(PINS.read_bytes())
        added = copy.deepcopy(baseline["releases"][-1])
        added.update(
            identity="f" * 64,
            tag="compatibility-website-" + "f" * 64,
            asset="compatibility-website-" + "f" * 64 + ".tar.gz",
        )
        previous = copy.deepcopy(baseline)
        previous["releases"] = sorted(
            [*previous["releases"], added], key=lambda pin: pin["identity"]
        )
        previous["latest_identity"] = added["identity"]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            old, proposed = root / "published.json", root / "proposed.json"
            old.write_text(json.dumps(previous))

            def check(value):
                proposed.write_text(json.dumps(value))
                return subprocess.run(
                    [
                        sys.executable,
                        str(HELPER),
                        "validate-update",
                        str(proposed),
                        str(PINS),
                        str(ROOT),
                        str(old),
                    ],
                    capture_output=True,
                )

            self.assertNotEqual(check(baseline).returncode, 0)
            self.assertEqual(check(previous).returncode, 0)
            changed = copy.deepcopy(previous)
            changed["releases"][-1]["archive_sha256"] = "e" * 64
            self.assertNotEqual(check(changed).returncode, 0)

    def test_selection_preserves_both_histories_and_latest_precedence(self):
        baseline = json.loads(PINS.read_bytes())

        def extend(value, digit):
            result = copy.deepcopy(value)
            pin = copy.deepcopy(value["releases"][-1])
            pin.update(
                identity=digit * 64,
                tag="compatibility-website-" + digit * 64,
                asset="compatibility-website-" + digit * 64 + ".tar.gz",
                release_title="Compatibility website",
            )
            result["releases"] = sorted(
                [*result["releases"], pin], key=lambda row: row["identity"]
            )
            result["latest_identity"] = pin["identity"]
            return result

        newer = extend(baseline, "f")
        equal_other_latest = copy.deepcopy(newer)
        equal_other_latest["latest_identity"] = baseline["latest_identity"]
        divergent = extend(baseline, "e")
        rewritten = copy.deepcopy(newer)
        rewritten["releases"][-1]["archive_sha256"] = "d" * 64
        union = extend(newer, "e")
        cases = [
            ("checked-in newer", newer, baseline, None, newer),
            ("served newer", baseline, newer, None, newer),
            (
                "equal maps preserve served latest",
                newer,
                equal_other_latest,
                None,
                equal_other_latest,
            ),
            ("explicit latest precedence", newer, equal_other_latest, newer, newer),
            ("explicit union preserves both", newer, divergent, union, union),
            ("divergent maps", newer, divergent, None, None),
            ("equal keys changed descriptor", newer, rewritten, None, None),
            ("explicit cannot drop served pin", baseline, newer, baseline, None),
            ("explicit cannot rewrite descriptor", newer, newer, rewritten, None),
        ]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pins = root / ".github/compatibility-site-releases.json"
            pins.parent.mkdir()
            pins.write_text(json.dumps(baseline))

            def git(*args):
                subprocess.run(
                    ["git", *args], cwd=root, check=True, capture_output=True
                )

            git("init", "-q")
            git("add", str(pins.relative_to(root)))
            git(
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "Registry fixture",
            )
            published, requested = root / "served.json", root / "explicit.json"
            for name, checked, served, explicit, expected in cases:
                with self.subTest(name=name):
                    pins.write_text(json.dumps(checked))
                    published.write_text(json.dumps(served))
                    argv = [
                        sys.executable,
                        str(HELPER),
                        "select-registry",
                        str(pins),
                        str(root),
                        str(published),
                    ]
                    if explicit is not None:
                        requested.write_text(json.dumps(explicit))
                        argv.append(str(requested))
                    result = subprocess.run(argv, capture_output=True)
                    if expected is None:
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn(b"refused", result.stderr)
                    else:
                        self.assertEqual(result.returncode, 0, result.stderr.decode())
                        self.assertEqual(json.loads(result.stdout), expected)
            # Both live maps can agree and still have dropped a committed pin.
            pins.write_text(json.dumps(newer))
            git("add", str(pins.relative_to(root)))
            git(
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "Retain newer registry",
            )
            git(
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "Later fixture revision",
            )
            pins.write_text(json.dumps(baseline))
            published.write_text(json.dumps(baseline))
            result = subprocess.run(
                [
                    sys.executable,
                    str(HELPER),
                    "select-registry",
                    str(pins),
                    str(root),
                    str(published),
                ],
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"removed published identity", result.stderr)

    def test_history_gate_refuses_untracked_registry_in_enclosing_repo(self):
        # B2: the append-only gate must refuse a registry that is not a
        # tracked path in the repository it is given.  Before the
        # hardening, git run in an untracked directory inside an
        # enclosing repository found that repository, listed no history,
        # and the gate verified against 0 historical versions.
        baseline = json.loads(PINS.read_bytes())
        with tempfile.TemporaryDirectory() as directory:
            outer = Path(directory) / "outer"
            (outer / ".github").mkdir(parents=True)
            tracked = outer / ".github/compatibility-site-releases.json"
            tracked.write_text(json.dumps(baseline))

            def git(*args, cwd):
                subprocess.run(
                    ["git", *args], cwd=cwd, check=True, capture_output=True
                )

            git("init", "-q", cwd=outer)
            git("add", str(tracked.relative_to(outer)), cwd=outer)
            git(
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "Outer registry",
                cwd=outer,
            )
            git(
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "Later outer revision",
                cwd=outer,
            )

            # Control: the tracked registry validates (its history exists).
            control = subprocess.run(
                [sys.executable, str(HELPER), "validate", str(tracked), str(outer)],
                capture_output=True,
            )
            self.assertEqual(control.returncode, 0, control.stderr.decode())
            self.assertIn(b"historical versions", control.stdout)

            inner = outer / "untracked"
            (inner / ".github").mkdir(parents=True)
            untracked = inner / ".github/compatibility-site-releases.json"
            untracked.write_text(json.dumps(baseline))

            # validate against the untracked inner root: old behavior
            # verified against 0 historical versions inside the enclosing
            # repository; the gate must refuse instead.
            result = subprocess.run(
                [sys.executable, str(HELPER), "validate", str(untracked), str(inner)],
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"refused", result.stderr)

            # select-registry and validate-update against the same inner
            # root must refuse the same way, in the layout the rebuild
            # adapter uses.
            previous = inner / "served.json"
            previous.write_text(json.dumps(baseline))
            for argv in (
                [str(HELPER), "select-registry", str(untracked), str(inner), str(previous)],
                [
                    str(HELPER),
                    "validate-update",
                    str(untracked),
                    str(untracked),
                    str(inner),
                    str(previous),
                ],
            ):
                outcome = subprocess.run(
                    [sys.executable, *argv], capture_output=True
                )
                self.assertNotEqual(outcome.returncode, 0, argv)
                self.assertIn(b"refused", outcome.stderr)

    def test_describe_reports_actual_tree_and_manifest_directories(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "assets").mkdir()
            (root / "assets/style.css").write_bytes(b"body {}")
            build = {
                "freshness_sha256": "a" * 64,
                "artifacts_sha256": "b" * 64,
                "tree_sha256": "c" * 64,
                "counts": {"cells": 1},
                "directories": [{"path": "assets", "mode": 0o555}],
            }
            (root / "build.json").write_text(json.dumps(build))
            result = subprocess.run(
                [sys.executable, str(HELPER), "describe", str(root)],
                capture_output=True,
                check=True,
            )
            described = json.loads(result.stdout)
            self.assertEqual(described["directories"], ["assets"])
            self.assertEqual(described["file_count"], 2)
            self.assertEqual(
                described["file_bytes"],
                sum(path.stat().st_size for path in root.rglob("*") if path.is_file()),
            )


BUILDER = ROOT / ".github/compatibility-site-builder.json"
# Registry order is identity order; publication order is deliberately different.
# Digit "3" was published before NOT_BEFORE, so no rule may keep it unless it is
# the latest build.
NOT_BEFORE = "2030-01-01T00:00:00Z"
PUBLISHED = {
    "2": "2030-01-05T05:00:00Z",
    "5": "2030-01-04T05:00:00Z",
    "1": "2030-01-03T05:00:00Z",
    "4": "2030-01-02T05:00:00Z",
    "3": "2029-12-31T05:00:00Z",
}
LATEST = "2"
PAYLOAD_BYTES = {"1": 3000, "2": 1000, "3": 5000, "4": 4000, "5": 2000}


class RetentionTests(unittest.TestCase):
    """The site serves the newest N builds and indexes them; releases keep all."""

    def setUp(self):
        scrubbed = mock.patch.dict(os.environ)
        scrubbed.start()
        self.addCleanup(scrubbed.stop)
        for name in REPOSITORY_LOCATION_VARIABLES:
            os.environ.pop(name, None)
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.addCleanup(self.make_writable, Path(directory.name))
        self.root = Path(directory.name)
        self.trees = self.root / "trees"
        self.trees.mkdir()
        self.metadata = self.root / "metadata"
        self.metadata.mkdir()
        pins = []
        for digit in sorted(PUBLISHED):
            pin = self.make_build(digit)
            pins.append(pin)
            (self.metadata / f"{pin['identity']}.json").write_text(
                json.dumps(
                    {
                        "tag_name": pin["tag"],
                        "name": pin["release_title"],
                        "draft": False,
                        "prerelease": False,
                        "published_at": PUBLISHED[digit],
                    }
                )
            )
        self.registry = {
            "schema_version": 1,
            "release_repository": "rrnewton/hermit",
            "latest_identity": LATEST * 64,
            "releases": pins,
        }
        self.registry_path = self.root / "releases.json"
        self.registry_path.write_text(json.dumps(self.registry))
        self.retention = copy.deepcopy(json.loads(BUILDER.read_bytes())["retention"])
        self.retention["not_before"] = NOT_BEFORE
        self.latest_bytes = next(
            pin["file_bytes"] for pin in pins if pin["identity"] == LATEST * 64
        )

    @staticmethod
    def make_writable(root):
        for path in [root, *root.rglob("*")]:
            if not path.is_symlink():
                path.chmod(0o700)

    def make_build(self, digit, commit=None):
        identity = digit * 64
        tree = self.trees / identity
        (tree / "assets").mkdir(parents=True)
        (tree / "assets/data.bin").write_bytes(digit.encode() * PAYLOAD_BYTES[digit])
        build = {
            "freshness_sha256": identity,
            "artifacts_sha256": "b" * 64,
            "tree_sha256": "c" * 64,
            "counts": {"cells": int(digit)},
            "directories": [{"path": "."}, {"path": "assets"}],
            "provenance": {"hermit_main_commit": commit or digit * 40},
        }
        if digit == "4" and commit is None:
            del build["provenance"]
        (tree / "build.json").write_text(json.dumps(build))
        described = json.loads(self.helper("describe", tree).stdout)
        tag = f"compatibility-website-{identity}"
        return {
            "archive_bytes": 1,
            "archive_member_count": described["file_count"]
            + len(described["directories"])
            + 1,
            "archive_sha256": "a" * 64,
            "artifacts_sha256": described["artifacts_sha256"],
            "asset": f"{tag}.tar.gz",
            "build_sha256": described["build_sha256"],
            "content_tree_sha256": described["content_tree_sha256"],
            "counts": described["counts"],
            "directories": described["directories"],
            "file_bytes": described["file_bytes"],
            "file_count": described["file_count"],
            "identity": described["identity"],
            "manifest_tree_sha256": described["manifest_tree_sha256"],
            "mode_sha256": described["mode_sha256"],
            "recursive_identity_sha256": described["recursive_identity_sha256"],
            "release_title": "Compatibility website",
            "tag": tag,
        }

    def helper(self, mode, *args, check=True):
        result = subprocess.run(
            [sys.executable, str(HELPER), mode, *map(str, args)],
            capture_output=True,
        )
        if check:
            self.assertEqual(result.returncode, 0, result.stderr.decode())
        return result

    def config(self, retention=None, text=None):
        path = self.root / "builder.json"
        if text is None:
            text = json.dumps({"retention": retention or self.retention})
        path.write_text(text)
        return path

    def retain(self, retention=None, check=True):
        return self.helper(
            "retain",
            self.registry_path,
            self.metadata,
            self.config(retention),
            check=check,
        )

    def kept(self, retention=None):
        result = self.retain(retention)
        return [line.split(" ") for line in result.stdout.decode().splitlines()]

    def index_of(self, digit):
        return str(sorted(PUBLISHED).index(digit))

    def expect(self, *digits):
        return [[self.index_of(digit), digit * 64] for digit in digits]

    def set_published(self, digit, value):
        path = self.metadata / f"{digit * 64}.json"
        path.write_text(json.dumps(dict(json.loads(path.read_bytes()), published_at=value)))

    def replace_build(self, digit, commit):
        """Rebuild one tree recording `commit`, and pin the new bytes."""
        tree = self.trees / (digit * 64)
        self.make_writable(tree)
        shutil.rmtree(tree)
        pin = self.make_build(digit, commit)
        index = int(self.index_of(digit))
        self.assertEqual(self.registry["releases"][index]["identity"], pin["identity"])
        self.registry["releases"][index] = pin
        self.registry_path.write_text(json.dumps(self.registry))

    def test_check_retention_applies_the_same_check_as_retain(self):
        result = self.helper("check-retention", BUILDER)
        self.assertIn(b"is the rule this publisher applies", result.stdout)
        wrong = self.config(dict(self.retention, rule="Keep the newest 5 builds."))
        result = self.helper("check-retention", wrong, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"rule is not the rule this publisher applies", result.stderr)
        for args in [(), (BUILDER, BUILDER)]:
            with self.subTest(arguments=len(args)):
                result = self.helper("check-retention", *args, check=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b"requires one builder-config path", result.stderr)

    def test_check_retention_also_requires_the_source_floor(self):
        # The rebuild asks check-retention before an expensive rebuild, so a pin
        # with no reviewed floor, or in the old shape that declared a count, is
        # refused there, not after.
        checked_in = json.loads(BUILDER.read_bytes())
        floor = checked_in["hermit_commit"]
        result = self.helper("check-retention", BUILDER)
        self.assertIn(
            f"builder config hermit_commit {floor} is the reviewed floor".encode(),
            result.stdout,
        )
        for case, change, message in (
            (
                "schema 2 declaring a count",
                {"schema": 2, "applicable_cell_count": 4282},
                b"builder config schema is 2, not 3",
            ),
            ("no schema", {"schema": None}, b"builder config schema is None, not 3"),
            (
                "no floor",
                {"hermit_commit": None},
                b"hermit_commit is not a full lowercase",
            ),
            (
                "abbreviated",
                {"hermit_commit": floor[:12]},
                b"hermit_commit is not a full",
            ),
            (
                "uppercase",
                {"hermit_commit": floor.upper()},
                b"hermit_commit is not a full",
            ),
            ("a ref name", {"hermit_commit": "main"}, b"hermit_commit is not a full"),
        ):
            config = dict(checked_in, retention=self.retention)
            for key, value in change.items():
                if value is None:
                    config.pop(key)
                else:
                    config[key] = value
            with self.subTest(case=case):
                result = self.helper(
                    "check-retention", self.config(text=json.dumps(config)), check=False
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
                self.assertNotIn(b"Traceback", result.stderr)

    def test_not_before_is_inclusive_to_the_second(self):
        retention = dict(self.retention, budget_bytes=10**12)
        self.set_published("4", NOT_BEFORE)
        self.assertEqual(self.kept(retention), self.expect("2", "5", "1", "4"))
        self.set_published("4", "2029-12-31T23:59:59Z")
        self.assertEqual(self.kept(retention), self.expect("2", "5", "1"))

    def test_equal_publication_times_keep_the_larger_identity(self):
        # Registry order is identity order, so a sort on time alone would keep
        # "1" here; the documented tie-break keeps "5".
        self.set_published("1", PUBLISHED["5"])
        retention = dict(self.retention, budget_bytes=10**12)
        self.assertEqual(
            self.kept(dict(retention, max_builds=2)), self.expect("2", "5")
        )
        self.assertEqual(
            self.kept(dict(retention, max_builds=3)), self.expect("2", "5", "1")
        )

    def test_checked_in_builder_config_states_the_rule_this_publisher_applies(self):
        retention = json.loads(BUILDER.read_bytes())["retention"]
        # Owner decision: N = floor(1 GB / the latest build's size), capped at 100.
        self.assertEqual(retention["budget_bytes"], 1_000_000_000)
        self.assertEqual(retention["max_builds"], 100)
        result = self.helper("retain", self.registry_path, self.metadata, BUILDER)
        self.assertIn(b"(N = 100)", result.stderr)

    def test_retain_keeps_the_newest_n_published_builds(self):
        cases = [
            ("budget gives N = 3", 3 * self.latest_bytes + self.latest_bytes - 1, 100,
             ["2", "5", "1"]),
            ("budget exactly N = 2", 2 * self.latest_bytes, 100, ["2", "5"]),
            ("max_builds caps N", 10**12, 2, ["2", "5"]),
            ("not_before excludes the early build", 10**12, 100, ["2", "5", "1", "4"]),
            ("budget below one build still keeps the latest", self.latest_bytes - 1, 100,
             ["2"]),
        ]
        for name, budget, maximum, digits in cases:
            with self.subTest(name=name):
                retention = dict(self.retention, budget_bytes=budget, max_builds=maximum)
                self.assertEqual(self.kept(retention), self.expect(*digits))
        result = self.retain(dict(self.retention, budget_bytes=3 * self.latest_bytes))
        self.assertIn(b"keeping 3 of 5 compatibility websites (N = 3)", result.stderr)

    def test_the_latest_build_is_kept_even_when_not_newest_or_before_not_before(self):
        self.registry["latest_identity"] = "3" * 64
        self.registry_path.write_text(json.dumps(self.registry))
        self.assertEqual(
            self.kept(dict(self.retention, budget_bytes=10**12)),
            self.expect("2", "5", "1", "4", "3"),
        )
        self.assertEqual(
            self.kept(dict(self.retention, budget_bytes=10**12, max_builds=3)),
            self.expect("2", "5", "3"),
        )
        self.assertEqual(
            self.kept(dict(self.retention, budget_bytes=10**12, max_builds=1)),
            self.expect("3"),
        )

    def test_retain_refuses_a_config_it_does_not_implement(self):
        wrong = [
            ("rule", "Keep the newest 5 builds.", b"rule is not the rule"),
            ("budget_bytes", 0, b"budget_bytes is not a positive integer"),
            ("budget_bytes", "1000000000", b"budget_bytes is not a positive integer"),
            ("max_builds", True, b"max_builds is not a positive integer"),
            ("max_builds", -1, b"max_builds is not a positive integer"),
            ("not_before", "2030-01-01", b"not_before is not a UTC timestamp"),
            ("not_before", "2030-02-30T00:00:00Z", b"not_before is not a valid UTC"),
            ("extra", 1, b"retention fields are not exact"),
        ]
        for key, value, message in wrong:
            with self.subTest(key=key, value=value):
                result = self.retain(dict(self.retention, **{key: value}), check=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
        missing = dict(self.retention)
        del missing["max_builds"]
        result = self.retain(missing, check=False)
        self.assertIn(b"retention fields are not exact", result.stderr)
        duplicated = json.dumps({"retention": self.retention})[:-1] + ', "retention": {}}'
        path = self.config(text=duplicated)
        result = self.helper(
            "retain", self.registry_path, self.metadata, path, check=False
        )
        self.assertIn(b"duplicate object key 'retention'", result.stderr)

    def test_retain_refuses_release_metadata_that_disagrees_with_its_pin(self):
        path = self.metadata / f"{'5' * 64}.json"
        original = json.loads(path.read_bytes())
        wrong = [
            ("tag_name", "compatibility-website-" + "1" * 64, b"disagrees with the pin"),
            ("name", "Other title", b"disagrees with the pin"),
            ("draft", True, b"disagrees with the pin"),
            ("prerelease", None, b"disagrees with the pin"),
            ("published_at", "2030-01-04 05:00:00", b"published_at is not a UTC"),
            ("published_at", None, b"published_at is not a UTC"),
        ]
        for key, value, message in wrong:
            with self.subTest(key=key, value=value):
                path.write_text(json.dumps(dict(original, **{key: value})))
                result = self.retain(check=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
        path.unlink()
        result = self.retain(check=False)
        self.assertIn(b"cannot read release metadata", result.stderr)

    def publish(self, digits):
        root = self.root / "publication"
        root.mkdir()
        for digit in digits:
            shutil.copytree(self.trees / (digit * 64), root / (digit * 64))
        return root

    def finalize(self, root, retention, check=True):
        return self.helper(
            "finalize",
            self.registry_path,
            root,
            self.metadata,
            self.config(retention),
            check=check,
        )

    def test_finalize_serves_the_plan_and_indexes_it(self):
        retention = dict(self.retention, budget_bytes=10**12, max_builds=3)
        root = self.publish(["1", "2", "5"])
        result = self.finalize(root, retention)
        self.assertIn(b"verified 3 retained compatibility websites of 5 released (N = 3)",
                      result.stdout)
        self.assertEqual(
            sorted(path.name for path in root.iterdir()),
            sorted(["1" * 64, "2" * 64, "5" * 64, "latest", "releases.json", "builds"]),
        )
        self.assertEqual(json.loads((root / "releases.json").read_bytes()), self.registry)
        self.assertEqual(
            (root / "latest/assets/data.bin").read_bytes(),
            (self.trees / ("2" * 64) / "assets/data.bin").read_bytes(),
        )
        page = (root / "builds/index.html").read_text()
        self.assertEqual(sorted(path.name for path in (root / "builds").iterdir()),
                         ["index.html"])
        for digit in ("2", "5", "1"):
            self.assertEqual(page.count(f'href="../{digit * 64}/"'), 1, digit)
            self.assertIn(f"/commit/{digit * 40}\"><code>{digit * 12}</code>", page)
        for digit in ("3", "4"):
            self.assertNotIn(digit * 64, page)
        # Newest first, in US Eastern time, with the latest build marked.
        positions = [page.index(f"../{digit * 64}/") for digit in ("2", "5", "1")]
        self.assertEqual(positions, sorted(positions))
        self.assertIn("2030-01-05 00:00 ET", page)
        self.assertEqual(page.count("(latest)"), 1)
        self.assertIn("so N = 3", page)
        self.assertIn("This site keeps 3 compatibility website builds, newest first.",
                      page)
        self.assertIn("N uses only the latest build's size, so the kept builds together "
                      "can hold more or less than the budget", page)
        self.assertIn("newest build is not counted.", page)
        self.assertIn("Apart from the latest build, builds published before "
                      "2029-12-31 19:00 ET are not kept here.", page)
        self.assertIn('href="../releases.json"', page)
        self.assertIn('href="../latest/"', page)

    def test_finalize_marks_a_build_without_a_recorded_hermit_commit(self):
        retention = dict(self.retention, budget_bytes=10**12)
        root = self.publish(["1", "2", "4", "5"])
        self.finalize(root, retention)
        page = (root / "builds/index.html").read_text()
        self.assertEqual(page.count("not recorded"), 1)

    def test_finalize_shows_only_a_full_lowercase_hermit_commit(self):
        retention = dict(self.retention, budget_bytes=10**12)
        for value, raw in [
            ("ABCDEF0123" * 4, "ABCDEF0123"),
            (("abcdef0123" * 4)[:39], "abcdef0123"),
            ("<i>" + "c" * 37, "<i>"),
        ]:
            with self.subTest(value=value):
                self.replace_build("5", value)
                root = self.publish(["1", "2", "4", "5"])
                try:
                    self.finalize(root, retention)
                    page = (root / "builds/index.html").read_text()
                    self.assertEqual(page.count("not recorded"), 2)
                    self.assertNotIn(raw, page)
                    self.assertIn(f"/commit/{'1' * 40}\"", page)
                finally:
                    self.make_writable(root)
                    shutil.rmtree(root)

    def test_finalize_words_a_single_kept_build_in_the_singular(self):
        retention = dict(self.retention, budget_bytes=self.latest_bytes - 1)
        root = self.publish(["2"])
        self.finalize(root, retention)
        page = (root / "builds/index.html").read_text()
        self.assertIn("so N = 1", page)
        self.assertIn("This site keeps 1 compatibility website build. It is a complete "
                      "copy", page)
        self.assertNotIn("builds, newest first", page)
        self.assertNotIn("together they hold", page)

    def test_the_site_landing_page_links_the_builds_index(self):
        landing = (ROOT / "docs/site/index.html").read_text()
        self.assertIn('href="compatibility/builds/"', landing)

    def test_finalize_refuses_a_publication_that_is_not_the_plan(self):
        retention = dict(self.retention, budget_bytes=10**12, max_builds=3)
        for name, digits in [
            ("a pruned build is still served", ["1", "2", "4", "5"]),
            ("a kept build is missing", ["2", "5"]),
            ("an excluded build is served", ["1", "2", "3", "5"]),
        ]:
            with self.subTest(name=name):
                root = self.publish(digits)
                try:
                    result = self.finalize(root, retention, check=False)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(b"do not exactly match the release registry's "
                                  b"retention plan", result.stderr)
                    self.assertFalse((root / "builds").exists())
                    self.assertFalse((root / "releases.json").exists())
                finally:
                    self.make_writable(root)
                    shutil.rmtree(root)
        root = self.publish(["1", "2", "5"])
        (root / ("5" * 64) / "assets/data.bin").write_bytes(b"changed")
        result = self.finalize(root, retention, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"retained tree {'5' * 64} disagrees".encode(), result.stderr)


CATALOGUE = "ci/compat-envelope/cells.json"
SUMMARY = Path("data/site-summary.json.gz")


def git(root, *args):
    """Run git in a fixture repository and return its stripped output."""
    result = subprocess.run(
        [
            "git",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            *map(str, args),
        ],
        cwd=root,
        check=True,
        capture_output=True,
    )
    return result.stdout.decode().strip()


def cell_identity(name):
    """A cell's identity under hermit's key: lane, category, test, mode, backend."""
    return {
        "lane": "portable",
        "category": "fixture",
        "test": f"fixture/{name}",
        "mode": "verify",
        "backend": "ptrace",
    }


def catalogue_of(cells):
    """The cells.json cells a summary's cells imply: same identities, each
    green when applicable and not-applicable otherwise."""
    return [
        {
            **{field: cell[field] for field in cell_identity("x")},
            "status": "not-applicable" if cell["never_run_by_policy"] else "green",
        }
        for cell in cells
    ]


def sha256_of(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class Line:
    """A full-history fixture repository on branch main; commit() adds a
    first-parent commit holding the given cells.json cells."""

    def __init__(self, root):
        self.root = root
        root.mkdir(parents=True)
        git(root, "init", "-q", "-b", "main")

    def commit(self, cells, message="catalogue"):
        path = self.root / CATALOGUE
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({"schema": 9, "cells": cells}))
        git(self.root, "add", CATALOGUE)
        git(self.root, "commit", "-q", "--allow-empty", "-m", message)
        return git(self.root, "rev-parse", "HEAD")


class GateFixture:
    """Registries, summaries and builder configs for check-publishable."""

    # The served and planted builds of 2026-11-21: b1d671880e71 served 2,509
    # green and 679 red cells; c938603380d1 replaced it with 0 and 0.
    SERVED, BROKEN, NEW = "b" * 64, "c" * 64, "d" * 64

    def setUp(self):
        # Every repository these tests make is named explicitly; inherited
        # repository-location variables would redirect it (see
        # NightlyRegistryTests.setUp).
        scrubbed = mock.patch.dict(os.environ)
        scrubbed.start()
        self.addCleanup(scrubbed.stop)
        for name in REPOSITORY_LOCATION_VARIABLES:
            os.environ.pop(name, None)
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        baseline = json.loads(PINS.read_bytes())
        self.template = copy.deepcopy(baseline["releases"][-1])
        # The cells.json cells each summary() tree implies, which check()
        # commits at the candidate's Hermit commit unless a test names others.
        self.catalogues = {}
        self.runs = 0

    def pin(self, identity, green, red):
        pin = copy.deepcopy(self.template)
        pin.update(
            identity=identity,
            tag="compatibility-website-" + identity,
            asset="compatibility-website-" + identity + ".tar.gz",
            release_title="Compatibility website " + identity,
        )
        pin["counts"] = dict(pin["counts"], green_cell_count=green, red_cell_count=red)
        return pin

    def registry(self, latest, pins):
        return {
            "schema_version": 1,
            "release_repository": "rrnewton/hermit",
            "latest_identity": latest,
            "releases": sorted(pins, key=lambda pin: pin["identity"]),
        }

    def write_summary(self, name, cells):
        path = self.root / name / SUMMARY
        path.parent.mkdir(parents=True, exist_ok=True)
        with gzip.open(path, "wb") as stream:
            stream.write(json.dumps({"cells": cells}).encode())
        return path

    def summary_cells(self, passes, red, when, never=3, not_applicable=0):
        rows = (
            [("pass", when, False)] * passes
            + [("product_failure", when, False)] * red
            + [(None, None, False)] * never
            + [(None, None, True)] * not_applicable
        )
        return [
            {
                **cell_identity(f"t{index}"),
                "latest_result": result,
                "latest_result_time": recorded,
                "never_run_by_policy": policy,
            }
            for index, (result, recorded, policy) in enumerate(rows)
        ]

    def summary(self, name, passes, red, when, never=3, not_applicable=0):
        cells = self.summary_cells(passes, red, when, never, not_applicable)
        self.catalogues[self.root / name] = catalogue_of(cells)
        return self.write_summary(name, cells)

    def builder_config(self, path, hermit_commit, **changes):
        """The checked-in builder config with its floor (hermit_commit)
        replaced and any other keys changed (None removes a key)."""
        config = json.loads(BUILDER.read_bytes())
        for key, value in {"hermit_commit": hermit_commit, **changes}.items():
            if value is None:
                config.pop(key, None)
            else:
                config[key] = value
        path.write_text(json.dumps(config))
        return path

    def gate(
        self,
        proposed,
        published,
        tree,
        served_summary,
        served_build,
        config,
        repository,
    ):
        self.runs += 1
        files = []
        for name, value in (("proposed", proposed), ("published", published)):
            files.append(self.root / f"{name}-{self.runs}.json")
            files[-1].write_text(json.dumps(value))
        return subprocess.run(
            [
                sys.executable,
                str(HELPER),
                "check-publishable",
                *map(str, files),
                str(tree),
                str(served_summary),
                str(served_build),
                str(config),
                str(repository),
            ],
            capture_output=True,
            text=True,
        )

    @staticmethod
    def bound(registry, digests):
        """A copy of registry whose pins record the given build_sha256s."""
        registry = copy.deepcopy(registry)
        for pin in registry["releases"]:
            if pin["identity"] in digests:
                pin["build_sha256"] = digests[pin["identity"]]
        return registry


class PublicationGateTests(GateFixture, unittest.TestCase):
    """check-publishable keeps the served page when a new latest is broken."""

    def check(self, proposed, published, tree, served, catalogue=None, config=None):
        """check-publishable on a fresh line, builder pin -> served build ->
        candidate -> dispatched tip, every commit holding the tree's implied
        catalogue (or `catalogue`). Each pin records the digest of the
        build.json written for it, so these tests judge their own rule."""
        self.runs += 1
        base = self.root / f"check-{self.runs}"
        cells = catalogue if catalogue is not None else self.catalogues.get(tree, [])
        line = Line(base / "repository")
        floor = line.commit(cells, "builder pin")
        served_commit = line.commit(cells, "served build")
        candidate_commit = line.commit(cells, "candidate build")
        line.commit(cells, "dispatched tip")
        served_build = base / "served-build.json"
        served_build.write_text(
            json.dumps({"provenance": {"hermit_commit": served_commit}})
        )
        digests = {published["latest_identity"]: sha256_of(served_build)}
        if tree.is_dir():
            build = tree / "build.json"
            build.write_text(
                json.dumps({"provenance": {"hermit_commit": candidate_commit}})
            )
            digests.setdefault(proposed["latest_identity"], sha256_of(build))
        if config is None:
            config = self.builder_config(base / "builder.json", floor)
        return self.gate(
            self.bound(proposed, digests),
            self.bound(published, digests),
            tree,
            served,
            served_build,
            config,
            line.root,
        )

    def served_page(self, green=2509, red=679, when="2026-11-17T03:10:19Z"):
        served = self.pin(self.SERVED, green, red)
        summary = self.summary("served", green, red, when)
        return served, self.registry(self.SERVED, [served]), summary

    def test_a_planted_zero_green_build_is_refused(self):
        served, published, served_summary = self.served_page()
        broken = self.pin(self.BROKEN, 0, 0)
        self.summary("broken", 0, 0, None, never=16289)
        result = self.check(
            self.registry(self.BROKEN, [served, broken]),
            published,
            self.root / "broken",
            served_summary,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.BROKEN} has 0 green cells", result.stderr)
        self.assertIn(f"keeping the served latest build {self.SERVED}", result.stderr)

    def test_a_normal_new_build_is_accepted(self):
        served, published, served_summary = self.served_page()
        new = self.pin(self.NEW, 2515, 677)
        self.summary("new", 2515, 677, "2026-12-01T09:30:00.123456+00:00")
        result = self.check(
            self.registry(self.NEW, [served, new]),
            published,
            self.root / "new",
            served_summary,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"new build {self.NEW}: 2515 green cells", result.stdout)

    def test_a_new_build_keeping_less_than_half_the_green_cells_is_refused(self):
        served, published, served_summary = self.served_page(green=2508)
        for green, accepted in ((1254, True), (1253, False)):
            with self.subTest(green=green):
                new = self.pin(self.NEW, green, 679)
                tree = self.root / f"new-{green}"
                self.summary(tree.name, green, 679, "2026-12-01T09:30:00Z")
                result = self.check(
                    self.registry(self.NEW, [served, new]), published, tree, served_summary
                )
                self.assertEqual(result.returncode == 0, accepted, result.stderr)
                if not accepted:
                    self.assertIn("fewer than 1/2 of the served build's 2508", result.stderr)

    def test_a_new_build_must_record_a_measurement_no_older_than_the_served_page(self):
        served, published, served_summary = self.served_page()
        new = self.pin(self.NEW, 2509, 679)
        for when, message in (
            (None, "records no measurement time"),
            ("2026-11-16T21:00:00Z", "is older than the served page's"),
        ):
            with self.subTest(when=when):
                tree = self.root / f"new-{when}"
                path = tree / "data" / "site-summary.json.gz"
                path.parent.mkdir(parents=True)
                cells = [{"latest_result": "pass", "latest_result_time": when}] * 2509
                with gzip.open(path, "wb") as stream:
                    stream.write(json.dumps({"cells": cells}).encode())
                result = self.check(
                    self.registry(self.NEW, [served, new]), published, tree, served_summary
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)

    def test_a_new_build_passes_with_an_equal_or_absent_served_measurement_time(self):
        # A builder-pin bump rebuilds the same ledger: no test reruns, so the
        # newest time EQUALS the served page's and must pass. A served page
        # with no measurement time at all (c938 before the 2026-12-01
        # rollback) cannot make a new build stale.
        new = self.pin(self.NEW, 2509, 679)
        for case, served_when in (("equal", "2026-11-14T07:07:11Z"), ("absent", None)):
            with self.subTest(case=case):
                served = self.pin(self.SERVED, 2509, 679)
                published = self.registry(self.SERVED, [served])
                served_summary = self.summary(
                    f"served-{case}", 0 if served_when is None else 2509, 0, served_when
                )
                tree = self.root / f"new-{case}"
                self.summary(tree.name, 2509, 679, "2026-11-14T07:07:11+00:00")
                result = self.check(
                    self.registry(self.NEW, [served, new]), published, tree, served_summary
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                expected = (
                    "the served page records no measurement time"
                    if served_when is None
                    else "the served page's newest is 2026-11-14T07:07:11+00:00"
                )
                self.assertIn(expected, result.stdout)

    def test_only_measured_cells_carry_the_newest_measurement_time(self):
        # The page's "Latest selected measurement" reads green and red cells;
        # a time on a cell with no result does not make a build fresh.
        served, published, served_summary = self.served_page()
        new = self.pin(self.NEW, 2509, 679)
        tree = self.root / "new"
        path = tree / "data" / "site-summary.json.gz"
        path.parent.mkdir(parents=True)
        cells = [{"latest_result": "pass", "latest_result_time": "2026-11-16T00:00:00Z"}] * 2509
        cells.append({"latest_result": None, "latest_result_time": "2026-12-01T00:00:00Z"})
        with gzip.open(path, "wb") as stream:
            stream.write(json.dumps({"cells": cells}).encode())
        result = self.check(
            self.registry(self.NEW, [served, new]), published, tree, served_summary
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("is older than the served page's", result.stderr)

    def test_unreadable_or_malformed_inputs_refuse_by_name(self):
        served, published, served_summary = self.served_page()
        new = self.pin(self.NEW, 2509, 679)
        proposed = self.registry(self.NEW, [served, new])
        missing = self.check(proposed, published, self.root / "absent", served_summary)
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("cannot read the candidate site summary", missing.stderr)

        corrupt = self.root / "corrupt" / "data" / "site-summary.json.gz"
        corrupt.parent.mkdir(parents=True)
        corrupt.write_bytes(gzip.compress(b'{"cells": []}')[:-12] + b"\x00" * 12)
        result = self.check(proposed, published, self.root / "corrupt", served_summary)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot read the candidate site summary", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

        for name, when in (("zoneless", "2026-12-01T09:30:00"), ("garbled", "yesterday")):
            with self.subTest(timestamp=when):
                self.summary(name, 2509, 679, when)
                result = self.check(proposed, published, self.root / name, served_summary)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("latest_result_time", result.stderr)

        uncounted = copy.deepcopy(new)
        del uncounted["counts"]["green_cell_count"]
        self.summary("uncounted", 2509, 679, "2026-12-01T09:30:00Z")
        result = self.check(
            self.registry(self.NEW, [served, uncounted]),
            published,
            self.root / "uncounted",
            served_summary,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("records no green_cell_count", result.stderr)

    def test_a_restore_faces_the_half_rule_but_not_the_time_rule(self):
        # Restoring an older published build while the served page shows
        # NEWER times passes (rollback); restoring one with under half the
        # served green cells is refused like any replacement.
        served = self.pin(self.SERVED, 2509, 679)
        older = self.pin(self.BROKEN, 2400, 700)
        published = self.registry(self.SERVED, [served, older])
        served_summary = self.summary("served", 2509, 679, "2026-11-30T00:00:00Z")
        self.summary("older", 2400, 700, "2026-11-10T00:00:00Z")
        result = self.check(
            self.registry(self.BROKEN, [served, older]),
            published,
            self.root / "older",
            served_summary,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"restoring published build {self.BROKEN}", result.stdout)
        thin = self.pin(self.BROKEN, 1200, 700)
        self.summary("thin", 1200, 700, "2026-11-10T00:00:00Z")
        result = self.check(
            self.registry(self.BROKEN, [served, thin]),
            self.registry(self.SERVED, [served, thin]),
            self.root / "thin",
            served_summary,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("fewer than 1/2 of the served build's 2509", result.stderr)

    def test_the_served_summary_must_count_the_green_cells_the_pin_records(self):
        served, published, served_summary = self.served_page()
        new = self.pin(self.NEW, 2509, 679)
        self.summary("new", 0, 0, "2026-12-01T09:30:00Z")
        result = self.check(
            self.registry(self.NEW, [served, new]),
            published,
            self.root / "new",
            served_summary,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("serves 0 passing cells but its pin records 2509", result.stderr)

    def test_restoring_a_published_build_is_judged_by_its_green_cells(self):
        # The 2026-12-01 rollback: served c938 (0 green), restore b1d6.
        served = self.pin(self.SERVED, 2509, 679)
        broken = self.pin(self.BROKEN, 0, 0)
        published = self.registry(self.BROKEN, [served, broken])
        broken_summary = self.summary("broken", 0, 0, None, never=16289)
        self.summary("restored", 2509, 679, "2026-11-17T03:10:19Z")
        result = self.check(
            self.registry(self.SERVED, [served, broken]),
            published,
            self.root / "restored",
            broken_summary,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"restoring published build {self.SERVED}", result.stdout)
        # Restoring a published 0-green build is refused like a new one.
        served_summary = self.summary("served-b", 2509, 679, "2026-11-17T03:10:19Z")
        result = self.check(
            self.registry(self.BROKEN, [served, broken]),
            self.registry(self.SERVED, [served, broken]),
            self.root / "broken",
            served_summary,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("has 0 green cells", result.stderr)

    def test_an_unchanged_latest_is_not_a_replacement(self):
        served, published, served_summary = self.served_page()
        result = self.check(published, published, self.root / "absent", served_summary)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"latest stays {self.SERVED}", result.stdout)

    # A new build serves exactly the cells of cells.json at the Hermit commit
    # its build.json names; the builder config declares no count.
    # CatalogueGateTests plants each way to break that. Here 2,509 + 679 + 3 =
    # 3,191 applicable cells beside 40 not-applicable ones.
    APPLICABLE = 2509 + 679 + 3

    def test_a_new_build_serving_exactly_its_catalogue_reports_the_derived_count(self):
        served, published, served_summary = self.served_page()
        new = self.pin(self.NEW, 2509, 679)
        self.summary("new", 2509, 679, "2026-12-01T09:30:00Z", not_applicable=40)
        result = self.check(
            self.registry(self.NEW, [served, new]),
            published,
            self.root / "new",
            served_summary,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            f"{self.APPLICABLE} applicable cells of {self.APPLICABLE + 40}, exactly "
            f"{CATALOGUE} at hermit ",
            result.stdout,
        )

    def test_a_builder_config_without_a_reviewed_floor_is_refused(self):
        served, published, served_summary = self.served_page()
        new = self.pin(self.NEW, 2509, 679)
        self.summary("new", 2509, 679, "2026-12-01T09:30:00Z")
        proposed = self.registry(self.NEW, [served, new])
        floor = "a" * 40
        for case, hermit_commit, changes, message in (
            (
                "schema 2 declaring a count",
                floor,
                {"schema": 2, "applicable_cell_count": self.APPLICABLE},
                "builder config schema is 2, not 3",
            ),
            ("no floor", None, {}, "hermit_commit is not a full lowercase commit"),
            ("abbreviated", floor[:12], {}, "hermit_commit is not a full lowercase"),
        ):
            config = self.builder_config(self.root / f"builder-{case}.json", hermit_commit, **changes)
            # Refused before judging: an unchanged latest needs a valid pin too.
            for name, registry in (("new", proposed), ("unchanged", published)):
                with self.subTest(case=case, latest=name):
                    result = self.check(
                        registry, published, self.root / "new", served_summary, config=config
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(message, result.stderr)
                    self.assertNotIn("Traceback", result.stderr)

    def test_a_candidate_cell_without_a_boolean_never_run_by_policy_is_refused(self):
        served, published, served_summary = self.served_page()
        new = self.pin(self.NEW, 2509, 679)
        tree = self.root / "new"
        cells = self.summary_cells(2509, 679, "2026-12-01T09:30:00Z", never=0)
        odd_identity = cell_identity("odd")
        catalogue = catalogue_of(cells) + [dict(odd_identity, status="green")]
        for case, flag in (("absent", None), ("text", "false")):
            with self.subTest(case=case):
                odd = dict(odd_identity, latest_result=None, latest_result_time=None)
                if flag is not None:
                    odd["never_run_by_policy"] = flag
                self.write_summary("new", cells + [odd])
                result = self.check(
                    self.registry(self.NEW, [served, new]),
                    published,
                    tree,
                    served_summary,
                    catalogue=catalogue,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(
                    f"the candidate site summary cell {2509 + 679} has no boolean "
                    "never_run_by_policy",
                    result.stderr,
                )

    def test_a_restore_is_not_judged_by_the_catalogue(self):
        # Restoring an already-published build (a rollback) keeps the restore
        # rules: its population and commit are fixed historical facts, so it
        # needs no repository and no served build.json at all.
        served = self.pin(self.SERVED, 2509, 679)
        older = self.pin(self.NEW, 2509, 679)
        published = self.registry(self.SERVED, [served, older])
        served_summary = self.summary("served", 2509, 679, "2026-11-17T03:10:19Z")
        self.summary("older", 2509, 679, "2026-11-01T00:00:00Z")
        result = self.gate(
            self.registry(self.NEW, [served, older]),
            published,
            self.root / "older",
            served_summary,
            self.root / "no-served-build.json",
            self.builder_config(self.root / "builder.json", "a" * 40),
            self.root / "no-repository",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"restoring published build {self.NEW}", result.stdout)

    def test_an_unchanged_latest_needs_no_repository_or_served_build(self):
        served, published, served_summary = self.served_page()
        result = self.gate(
            published,
            published,
            self.root / "absent",
            served_summary,
            self.root / "no-served-build.json",
            self.builder_config(self.root / "builder.json", "a" * 40),
            self.root / "no-repository",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"latest stays {self.SERVED}", result.stdout)

    def test_a_stale_five_argument_caller_is_refused_by_name(self):
        served, published, served_summary = self.served_page()
        files = []
        for name in ("proposed", "published"):
            files.append(self.root / f"{name}.json")
            files[-1].write_text(json.dumps(published))
        result = subprocess.run(
            [
                sys.executable,
                str(HELPER),
                "check-publishable",
                *map(str, files),
                str(self.root / "absent"),
                str(served_summary),
                str(BUILDER),
            ],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("served latest build.json, builder config, and repository root", result.stderr)

    def test_docs_workflow_runs_the_gate_before_finalize(self):
        workflow = (ROOT / ".github/workflows/docs.yml").read_text()
        gate = workflow.index("publish-compatibility-site.py check-publishable")
        finalize = workflow.index("finalize \"$pins\" target/doc/compatibility")
        extract = workflow.index("publish-compatibility-site.py extract")
        self.assertLess(extract, gate)
        self.assertLess(gate, finalize)
        # The served summary and build.json are read from the gh-pages commit
        # the served registry came from, before the gate.
        for path in ("latest/data/site-summary.json.gz", "latest/build.json"):
            read = workflow.index(f"contents/compatibility/{path}?ref=$pages_sha")
            self.assertLess(extract, read)
            self.assertLess(read, gate)
        # The gate gets the served build.json, the reviewed builder config and
        # this full-history checkout, the dispatched line.
        self.assertIn(
            '"$served_build" .github/compatibility-site-builder.json .\n',
            workflow[gate:finalize],
        )


class CatalogueGateTests(GateFixture, unittest.TestCase):
    """A never-published build serves exactly cells.json at the Hermit commit
    its verified build.json names, and that commit lies on the dispatched line
    at or after the builder pin's hermit_commit and the served build's commit.
    Each plant below is refused for its own named reason."""

    WHEN = "2026-12-01T09:30:00Z"

    def setUp(self):
        super().setUp()
        # 3 passing, 1 red and 2 never-run applicable cells, 2 not applicable.
        self.summary("new", 3, 1, self.WHEN, never=2, not_applicable=2)
        self.summary("served", 3, 1, "2026-11-17T03:10:19Z", never=2, not_applicable=2)
        self.cells = self.catalogues[self.root / "new"]
        self.served_summary = self.root / "served" / SUMMARY
        self.line = Line(self.root / "repository")
        self.floor = self.line.commit(self.cells, "builder pin")
        self.served_commit = self.line.commit(self.cells, "served build")
        self.commit = self.line.commit(self.cells, "candidate build")
        self.tip = self.line.commit(self.cells, "dispatched tip")
        git(self.line.root, "checkout", "-q", "-b", "side", self.served_commit)
        self.side = self.line.commit(self.cells, "never merged")
        git(self.line.root, "checkout", "-q", "main")

    @staticmethod
    def build(record):
        return (
            {"provenance": {"hermit_commit": record}}
            if isinstance(record, str)
            else record
        )

    def judge(
        self,
        commit=None,
        served=None,
        floor=None,
        repository=None,
        tree=None,
        bind_candidate=True,
        bind_served=True,
    ):
        """Gate a new build naming `commit` (a hermit_commit, or a whole
        build.json object) against a served build naming `served`."""
        tree = tree or self.root / "new"
        build = tree / "build.json"
        build.write_text(
            json.dumps(self.build(self.commit if commit is None else commit))
        )
        served_build = self.root / "served-build.json"
        served_build.write_text(
            json.dumps(self.build(self.served_commit if served is None else served))
        )
        digests = {}
        if bind_candidate:
            digests[self.NEW] = sha256_of(build)
        if bind_served:
            digests[self.SERVED] = sha256_of(served_build)
        served_pin, new_pin = self.pin(self.SERVED, 3, 1), self.pin(self.NEW, 3, 1)
        return self.gate(
            self.bound(self.registry(self.NEW, [served_pin, new_pin]), digests),
            self.bound(self.registry(self.SERVED, [served_pin]), digests),
            tree,
            self.served_summary,
            served_build,
            self.builder_config(self.root / "builder.json", floor or self.floor),
            repository or self.line.root,
        )

    def assertRefused(self, result, *messages):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        for message in messages:
            self.assertIn(message, result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def extend(self, cells, message="later commit"):
        """Commit cells on main after the tip; returns the new commit."""
        return self.line.commit(cells, message)

    # Clean cases.

    def test_a_build_of_its_own_catalogue_passes_and_names_what_it_derived(self):
        result = self.judge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            f"6 applicable cells of 8, exactly {CATALOGUE} at hermit {self.commit}, "
            f"on the dispatched line {self.tip} at or after the builder pin's {self.floor}; "
            f"at or after the served build's hermit {self.served_commit}",
            result.stdout,
        )

    def test_equality_counts_at_the_floor_the_served_build_and_the_tip(self):
        for case, commit, served in (
            ("floor", self.floor, self.floor),
            ("served", self.served_commit, self.served_commit),
            ("tip", self.tip, self.served_commit),
        ):
            with self.subTest(case=case):
                result = self.judge(commit, served)
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_smaller_population_than_the_served_build_passes(self):
        # Cells do get removed: the gate holds a build to its own catalogue
        # and invents no ratchet on the count.
        cells = self.summary_cells(3, 1, self.WHEN, never=1, not_applicable=1)
        self.write_summary("new", cells)
        smaller = self.extend(catalogue_of(cells), "remove two cells")
        result = self.judge(smaller)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            f"5 applicable cells of 6, exactly {CATALOGUE} at hermit {smaller}",
            result.stdout,
        )

    # The population, by identity.

    def test_omitting_adding_or_swapping_a_cell_is_refused_even_at_an_equal_count(self):
        cells = self.summary_cells(3, 1, self.WHEN, never=2, not_applicable=2)
        never_run = cells[5]
        extra = dict(never_run, **cell_identity("extra"))
        flipped = [dict(cell) for cell in cells]
        flipped[5]["never_run_by_policy"] = True
        flipped[6]["never_run_by_policy"] = False
        for case, served_cells, message in (
            (
                "omitted",
                cells[:5] + cells[6:],
                f"1 missing from the page ({'/'.join(cell_identity('t5').values())})",
            ),
            (
                "added",
                cells + [extra],
                f"1 not in cells.json ({'/'.join(cell_identity('extra').values())})",
            ),
            ("swapped", cells[:5] + [extra] + cells[6:], "1 missing from the page"),
            ("flipped pair", flipped, "2 applicable on one side only"),
        ):
            with self.subTest(case=case):
                self.write_summary("new", served_cells)
                result = self.judge()
                self.assertRefused(
                    result,
                    f"serves cells that differ from {CATALOGUE} at hermit {self.commit}",
                    message,
                    f"keeping the served latest build {self.SERVED}",
                )
                if case == "swapped":
                    self.assertIn("1 not in cells.json", result.stderr)

    def test_a_build_claiming_a_newer_commit_than_the_catalogue_it_served_is_refused(
        self,
    ):
        # The wrong-generation case in its real shape: the next commit adds a
        # cell, and a build names that commit while serving this catalogue.
        newer = self.extend(
            self.cells + [dict(cell_identity("new-cell"), status="red")]
        )
        result = self.judge(newer)
        self.assertRefused(
            result,
            f"differ from {CATALOGUE} at hermit {newer}: 1 missing from the page",
        )

    # Ancestry.

    def test_a_build_below_the_floor_is_refused(self):
        result = self.judge(self.floor, self.floor, floor=self.commit)
        self.assertRefused(
            result,
            f"names hermit {self.floor}, which is not at or after the builder pin's "
            f"reviewed hermit_commit {self.commit}",
        )

    def test_a_build_below_the_served_build_is_refused_naming_the_pin_bump(self):
        # A manual rebuild builds exactly the pin: once the site serves a later
        # commit, the refusal says the pin has to move first.
        result = self.judge(self.floor)
        self.assertRefused(
            result,
            f"names hermit {self.floor}, which is not at or after the served "
            f"build's hermit {self.served_commit}",
            f"builds the builder pin's hermit_commit ({self.floor}), so bump the "
            "pin's parent_commit and hermit_commit together past it first",
            f"keeping the served latest build {self.SERVED}",
        )

    def test_a_build_off_the_dispatched_line_is_refused(self):
        # The side commit's cells.json says whatever its author wanted; it is
        # never read, because the commit is not on the line.
        tampered = self.summary_cells(3, 1, self.WHEN, never=2, not_applicable=2)
        del tampered[5]
        self.write_summary("new", tampered)
        git(self.line.root, "checkout", "-q", "side")
        side = self.line.commit(catalogue_of(tampered), "tampered catalogue")
        git(self.line.root, "checkout", "-q", "main")
        for commit in (self.side, side):
            with self.subTest(commit=commit):
                result = self.judge(commit)
                self.assertRefused(
                    result,
                    f"names hermit {commit}, which is not on the dispatched line {self.tip}",
                )

    def test_a_commit_the_repository_does_not_hold_is_refused(self):
        result = self.judge("f" * 40)
        self.assertRefused(
            result,
            f"names hermit {'f' * 40}, which is not a commit in the dispatched repository",
        )

    def test_a_builder_pin_off_the_dispatched_line_is_broken_not_stale(self):
        for floor in (self.side, "a" * 40):
            with self.subTest(floor=floor):
                result = self.judge(floor=floor)
                self.assertRefused(
                    result,
                    f"the builder pin's hermit_commit {floor} is not on the dispatched line {self.tip}",
                    "the pin is broken, not stale",
                )

    # Ancestry spoofing.

    def test_a_hermit_commit_that_is_not_a_full_commit_name_is_refused(self):
        for case, record in (
            ("a ref name", "HEAD"),
            ("a branch name", "main"),
            ("abbreviated", self.commit[:12]),
            ("uppercase", self.commit.upper()),
            ("a revision expression", self.tip + "~1"),
            ("missing", {"provenance": {}}),
            ("no provenance", {}),
            ("not a string", {"provenance": {"hermit_commit": 7}}),
        ):
            with self.subTest(case=case):
                result = self.judge(record)
                self.assertRefused(
                    result, "records no full lowercase provenance hermit_commit"
                )

    def test_a_tag_object_is_not_a_commit(self):
        git(self.line.root, "tag", "-a", "-m", "release", "fixture-tag", self.commit)
        tag = git(self.line.root, "rev-parse", "fixture-tag")
        self.assertNotEqual(tag, self.commit)
        result = self.judge(tag)
        self.assertRefused(
            result,
            f"names hermit {tag}, which is not a commit in the dispatched repository",
        )

    def test_a_replace_ref_cannot_put_a_side_commit_on_the_line(self):
        # With replace refs honoured, the tip would list the side commit as a
        # parent and the side commit would read as on the line.
        parent = git(self.line.root, "rev-parse", "HEAD^")
        git(self.line.root, "replace", "--graft", self.tip, parent, self.side)
        honoured = subprocess.run(
            ["git", "merge-base", "--is-ancestor", self.side, self.tip],
            cwd=self.line.root,
        )
        self.assertEqual(honoured.returncode, 0, "the plant must forge ancestry")
        result = self.judge(self.side)
        self.assertRefused(
            result, f"names hermit {self.side}, which is not on the dispatched line"
        )

    def test_a_graft_file_is_refused(self):
        grafts = (
            Path(git(self.line.root, "rev-parse", "--absolute-git-dir"))
            / "info"
            / "grafts"
        )
        grafts.parent.mkdir(exist_ok=True)
        grafts.write_text(f"{self.tip} {self.side}\n")
        # Replace refs being off doesn't stop a graft file: plain git now reads
        # the side commit as the tip's parent.
        forged = subprocess.run(
            [
                "git",
                "--no-replace-objects",
                "merge-base",
                "--is-ancestor",
                self.side,
                self.tip,
            ],
            cwd=self.line.root,
        )
        self.assertEqual(forged.returncode, 0, "the plant must forge ancestry")
        result = self.judge(self.side)
        self.assertRefused(result, "catalogue repository has a commit graft file")

    # Tampering with the candidate's inputs.

    def test_cells_json_is_read_from_the_commit_not_the_working_tree_or_the_candidate(
        self,
    ):
        # The summary drops a never-run cell; a working-tree cells.json and a
        # cells.json shipped inside the candidate tree both agree with it.
        # Only the committed cells.json at the build's commit counts.
        tampered = self.summary_cells(3, 1, self.WHEN, never=2, not_applicable=2)
        del tampered[5]
        self.write_summary("new", tampered)
        payload = json.dumps({"schema": 9, "cells": catalogue_of(tampered)})
        (self.line.root / CATALOGUE).write_text(payload)
        shipped = self.root / "new" / CATALOGUE
        shipped.parent.mkdir(parents=True)
        shipped.write_text(payload)
        self.assertTrue(git(self.line.root, "status", "--porcelain"))
        result = self.judge(self.tip)
        self.assertRefused(
            result,
            f"differ from {CATALOGUE} at hermit {self.tip}: 1 missing from the page",
        )

    def test_a_build_json_that_is_not_the_pinned_bytes_is_refused(self):
        result = self.judge(bind_candidate=False)
        self.assertRefused(
            result, f"candidate latest build.json disagrees with its pin {self.NEW}"
        )
        result = self.judge(bind_served=False)
        self.assertRefused(
            result, f"served latest build.json disagrees with its pin {self.SERVED}"
        )

    def test_an_unreadable_served_build_json_is_refused_by_name(self):
        result = self.judge()
        self.assertEqual(result.returncode, 0, result.stderr)
        (self.root / "served-build.json").unlink()
        served_pin, new_pin = self.pin(self.SERVED, 3, 1), self.pin(self.NEW, 3, 1)
        digests = {self.NEW: sha256_of(self.root / "new" / "build.json")}
        result = self.gate(
            self.bound(self.registry(self.NEW, [served_pin, new_pin]), digests),
            self.registry(self.SERVED, [served_pin]),
            self.root / "new",
            self.served_summary,
            self.root / "served-build.json",
            self.builder_config(self.root / "builder.json", self.floor),
            self.line.root,
        )
        self.assertRefused(result, "cannot read the served latest build.json")

    # Rollback of the served build.

    def test_a_served_build_without_a_commit_on_the_line_leaves_the_floor_in_charge(
        self,
    ):
        # A rollback to a build from before this line, or from another branch,
        # or one that recorded no commit, can't order a new build; the result
        # says the floor alone bounded it, and the floor still refuses.
        for case, served, said in (
            (
                "pre-line",
                "a" * 40,
                f"the served build's hermit {'a' * 40} is not on the dispatched line",
            ),
            (
                "another branch",
                self.side,
                f"the served build's hermit {self.side} is not on the dispatched line",
            ),
            (
                "no commit",
                {"provenance": {}},
                f"the served build {self.SERVED} records no hermit_commit",
            ),
            (
                "no provenance",
                {},
                f"the served build {self.SERVED} records no hermit_commit",
            ),
        ):
            with self.subTest(case=case):
                result = self.judge(self.floor, served)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(
                    said + ", so the builder pin's floor alone bounds the catalogue",
                    result.stdout,
                )
                result = self.judge(self.floor, served, floor=self.commit)
                self.assertRefused(
                    result, "not at or after the builder pin's reviewed hermit_commit"
                )

    def test_a_rollback_before_the_line_then_an_honest_build_terminates(self):
        # 1. Restore an older published build: judged by green cells only, so
        #    it needs neither a repository nor a served build.json.
        served = self.pin(self.SERVED, 3, 1)
        older = self.pin(self.BROKEN, 3, 1)
        restore = self.gate(
            self.registry(self.BROKEN, [served, older]),
            self.registry(self.SERVED, [served, older]),
            self.root / "new",
            self.served_summary,
            self.root / "no-served-build.json",
            self.builder_config(self.root / "builder.json", self.floor),
            self.root / "no-repository",
        )
        self.assertEqual(restore.returncode, 0, restore.stderr)
        self.assertIn(f"restoring published build {self.BROKEN}", restore.stdout)
        # 2. The restored build predates the line; the next honest build passes.
        result = self.judge(self.commit, "a" * 40)
        self.assertEqual(result.returncode, 0, result.stderr)

    # The repository and the catalogue.

    def test_a_shallow_or_enclosed_repository_is_refused(self):
        shallow = self.root / "shallow"
        subprocess.run(
            [
                "git",
                "clone",
                "-q",
                "--depth",
                "1",
                self.line.root.as_uri(),
                str(shallow),
            ],
            check=True,
            capture_output=True,
        )
        result = self.judge(repository=shallow)
        self.assertRefused(
            result, "full git history is required to judge a new build's Hermit commit"
        )
        enclosed = self.line.root / "untracked"
        enclosed.mkdir()
        result = self.judge(repository=enclosed)
        self.assertRefused(
            result, "catalogue repository root is not the repository top level"
        )
        result = self.judge(repository=self.root / "no-repository")
        self.assertRefused(result, "full git history is required")

    def test_a_catalogue_the_publisher_cannot_read_is_refused_by_name(self):
        duplicated = self.cells + [dict(self.cells[0])]
        unknown = [dict(self.cells[0], status="flaky")] + self.cells[1:]
        unnamed = [
            {k: v for k, v in self.cells[0].items() if k != "lane"}
        ] + self.cells[1:]
        for case, cells, message in (
            (
                "unknown status",
                unknown,
                "has status 'flaky', which this publisher reads as neither",
            ),
            (
                "duplicate identity",
                duplicated,
                f"lists cell {'/'.join(cell_identity('t0').values())} twice",
            ),
            ("no lane", unnamed, "cell 0 has no lane"),
        ):
            with self.subTest(case=case):
                commit = self.extend(cells, case)
                self.assertRefused(
                    self.judge(commit), f"{CATALOGUE} at hermit {commit}", message
                )
        path = self.line.root / CATALOGUE
        path.write_text("{")
        git(self.line.root, "commit", "-qam", "unparseable")
        commit = git(self.line.root, "rev-parse", "HEAD")
        self.assertRefused(
            self.judge(commit), f"cannot parse {CATALOGUE} at hermit {commit}"
        )
        git(self.line.root, "rm", "-q", CATALOGUE)
        git(self.line.root, "commit", "-qm", "no catalogue")
        commit = git(self.line.root, "rev-parse", "HEAD")
        self.assertRefused(
            self.judge(commit), f"cannot read {CATALOGUE} at hermit {commit}"
        )

    def test_a_summary_the_publisher_cannot_read_by_identity_is_refused_by_name(self):
        cells = self.summary_cells(3, 1, self.WHEN, never=2, not_applicable=2)
        for case, served_cells, message in (
            (
                "duplicate identity",
                cells + [dict(cells[4])],
                "the candidate site summary lists cell",
            ),
            (
                "no backend",
                [{k: v for k, v in cells[0].items() if k != "backend"}] + cells[1:],
                "the candidate site summary cell 0 has no backend",
            ),
        ):
            with self.subTest(case=case):
                self.write_summary("new", served_cells)
                self.assertRefused(self.judge(), message)


if __name__ == "__main__":
    unittest.main()
