#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

"""Validate and assemble release-pinned compatibility-site publications.

This standard-library Python is a semantic-preserving extraction of the
security-sensitive publisher previously embedded in docs.yml. A Rust port
would be a separate behavior change and is deliberately not part of this fix.
"""

import gzip
import hashlib
import html
import json
import os
import re
import stat
import subprocess
import sys
import tarfile
import zlib
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath
from typing import cast, NoReturn
from zoneinfo import ZoneInfo


def refuse(message: str) -> NoReturn:
    raise SystemExit(f"compatibility website refused: {message}")


PIN_FIELDS = {
    "archive_bytes",
    "archive_member_count",
    "archive_sha256",
    "artifacts_sha256",
    "asset",
    "build_sha256",
    "content_tree_sha256",
    "counts",
    "directories",
    "file_bytes",
    "file_count",
    "identity",
    "manifest_tree_sha256",
    "mode_sha256",
    "recursive_identity_sha256",
    "release_title",
    "tag",
}
HEX_FIELDS = {
    "archive_sha256",
    "artifacts_sha256",
    "build_sha256",
    "content_tree_sha256",
    "identity",
    "manifest_tree_sha256",
    "mode_sha256",
    "recursive_identity_sha256",
}
BOOTSTRAP_PIN_SHA256 = {
    "8feef179bed2bb48c81dd0bc8186d81df47c255d8c015dc4b0eb139eab439edc": "eb75c9063ed5e55c26037d6e3c6d29cf4ece47d4664966462b4bb690427c3db3",
}
RELEASE_REPOSITORY_PATTERN = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
DIRECTORY_PATTERN = re.compile(r"^[A-Za-z0-9_.-]+$")
COMMIT_PATTERN = re.compile(r"^[0-9a-f]{40}$")
UTC_TIMESTAMP_PATTERN = re.compile(
    r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$"
)
# The builder config states this rule in words beside its numbers. The words
# must match the rule implemented by retention_plan below.
RETENTION_FIELDS = {"budget_bytes", "max_builds", "not_before", "rule"}
RETENTION_RULE = (
    "Keep the newest N builds published at or after not_before, where "
    "N = min(max_builds, floor(budget_bytes / file_bytes of the latest build)), "
    "and at least 1. The latest build is always kept and counts toward N. "
    "Every build stays downloadable as its GitHub release asset."
)
BUILDS_DIRECTORY = "builds"
REGISTRY_FILE = "releases.json"
# The publication gate (require_publishable below). Owner, 2026-12-01: a broken
# copy must never be published; staying on the older page is better. On
# 2026-11-21 two builds with 0 green and 0 red cells (e7e59e00, c938603380d1)
# replaced b1d671880e71 (2,509 green, 679 red) as compatibility/latest/.
#
# A new latest build must keep at least MIN_GREEN_KEPT of the served latest
# build's green cells. Basis, compatibility/releases.json as served on
# 2026-12-01 with GitHub release publication times: of the 103 publications
# whose predecessor had green cells, e7e59e00 kept none of them; each of the
# other 102 kept at least 73.3% (334311c6840f, 2026-11-07: 3,327 to 2,438 on an
# unchanged 11,761-cell manifest; de05ed0286d4, 2026-10-14: 3,576 to 2,799 when
# the manifest shrank from 15,523 to 11,362 cells), and the remaining 100 kept
# at least 92.9%. One half refuses the failure class with margin below the
# largest drop a real change has made.
MIN_GREEN_KEPT = (1, 2)
SITE_SUMMARY_PATH = PurePosixPath("data/site-summary.json.gz")
# A new build's applicable population is derived, never declared: hermit's
# cells.json at the Hermit commit the build's own provenance names decides it.
# A cell is identified by hermit's own key (ci/manifest-plan
# manifest_metadata.rs cell_key, whose test binds exports to cells.json by
# it), and each status is applicable (green, red) or not (not-applicable); an
# unknown status refuses rather than being read as either.
CATALOGUE_PATH = "ci/compat-envelope/cells.json"
CELL_IDENTITY_FIELDS = ("lane", "category", "test", "mode", "backend")
CATALOGUE_STATUS_APPLICABLE = {"green": True, "red": True, "not-applicable": False}
BUILDER_CONFIG_SCHEMA = 3


def is_hex_digest(value: object) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 64
        and all(character in "0123456789abcdef" for character in value)
    )


def reject_duplicate_object(pairs: list[tuple[str, object]]) -> dict:
    value = {}
    for key, member in pairs:
        if key in value:
            refuse(f"release-pin registry contains duplicate object key {key!r}")
        value[key] = member
    return value


def load_registry_bytes(
    payload: bytes,
    source: str,
    require_plain_latest_title: bool = True,
) -> dict:
    try:
        registry = json.loads(payload, object_pairs_hook=reject_duplicate_object)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        refuse(f"cannot parse release-pin registry {source}: {error}")
    if not isinstance(registry, dict) or set(registry) != {
        "latest_identity",
        "release_repository",
        "releases",
        "schema_version",
    }:
        refuse("release-pin registry fields are not exact")
    if registry["schema_version"] != 1:
        refuse("release-pin registry schema is unsupported")
    repository = registry["release_repository"]
    if (
        not isinstance(repository, str)
        or RELEASE_REPOSITORY_PATTERN.fullmatch(repository) is None
    ):
        refuse("release repository is invalid")
    latest_identity = registry["latest_identity"]
    if not is_hex_digest(latest_identity):
        refuse("latest identity is not a lowercase SHA-256 digest")
    releases = registry["releases"]
    if not isinstance(releases, list) or not releases:
        refuse("release-pin registry has no releases")

    for pin in releases:
        if not isinstance(pin, dict) or set(pin) != PIN_FIELDS:
            refuse("release pin fields are not exact")
        if any(not is_hex_digest(pin[field]) for field in HEX_FIELDS):
            refuse("release pin contains an invalid digest")
        identity = pin["identity"]
        if pin["tag"] != f"compatibility-website-{identity}":
            refuse("release tag disagrees with its identity")
        if pin["asset"] != f"{pin['tag']}.tar.gz":
            refuse("release asset name disagrees with its tag")
        if not isinstance(pin["release_title"], str) or not pin["release_title"]:
            refuse("release title is empty")
        for field in (
            "archive_bytes",
            "archive_member_count",
            "file_bytes",
            "file_count",
        ):
            if (
                not isinstance(pin[field], int)
                or isinstance(pin[field], bool)
                or pin[field] <= 0
            ):
                refuse(f"release pin {field} is not a positive integer")
        directories = pin["directories"]
        if (
            not isinstance(directories, list)
            or not directories
            or directories != sorted(set(directories))
            or any(
                not isinstance(directory, str)
                or DIRECTORY_PATTERN.fullmatch(directory) is None
                for directory in directories
            )
        ):
            refuse("release directory inventory is invalid")
        counts = pin["counts"]
        if (
            not isinstance(counts, dict)
            or not counts
            or any(
                not isinstance(key, str)
                or not key
                or not isinstance(value, int)
                or isinstance(value, bool)
                or value < 0
                for key, value in counts.items()
            )
        ):
            refuse("release count inventory is invalid")
        if pin["archive_member_count"] != (pin["file_count"] + len(directories) + 1):
            refuse("archive member count disagrees with files and directories")

    identities = [pin["identity"] for pin in releases]
    if identities != sorted(set(identities)):
        refuse("release identities are not sorted and unique")
    if len({pin["tag"] for pin in releases}) != len(releases):
        refuse("release tags are not unique")
    if len({pin["asset"] for pin in releases}) != len(releases):
        refuse("release assets are not unique")
    if identities.count(latest_identity) != 1:
        refuse("latest identity does not name exactly one release pin")
    latest_pin = next(pin for pin in releases if pin["identity"] == latest_identity)
    if (
        require_plain_latest_title
        and "historical" in latest_pin["release_title"].casefold()
    ):
        refuse("latest release title must not use Historical wording")
    return registry


def load_registry(path: Path) -> dict:
    try:
        payload = path.read_bytes()
    except OSError as error:
        refuse(f"cannot read release-pin registry {path}: {error}")
    return load_registry_bytes(payload, str(path))


def pin_sha256(pin: dict) -> str:
    encoded = (
        json.dumps(pin, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()
        + b"\n"
    )
    return hashlib.sha256(encoded).hexdigest()


def require_append_only(
    current: dict,
    historical: list[dict],
    bootstrap: dict[str, str] = BOOTSTRAP_PIN_SHA256,
) -> None:
    current_by_identity = {pin["identity"]: pin for pin in current["releases"]}
    for identity, expected_sha256 in bootstrap.items():
        pin = current_by_identity.get(identity)
        if pin is None:
            refuse(f"current registry removed bootstrap identity {identity}")
        if pin_sha256(pin) != expected_sha256:
            refuse(f"current registry changed bootstrap pin {identity}")

    retained = {}
    # A committed registry row is permanent even if a manual Pages run
    # never published it. Git history is the only durable authority
    # available to distinguish old pins from newly proposed ones.
    for registry in historical:
        if registry["release_repository"] != current["release_repository"]:
            refuse("historical release repository disagrees with the current registry")
        for pin in registry["releases"]:
            identity = pin["identity"]
            if identity in retained and retained[identity] != pin:
                refuse(f"historical release pin changed for {identity}")
            retained[identity] = pin

    for identity, pin in retained.items():
        if identity not in current_by_identity:
            refuse(f"current registry removed published identity {identity}")
        if current_by_identity[identity] != pin:
            refuse(f"current registry changed published pin {identity}")


def select_registry(
    checked_in: dict, published: dict, explicit: dict | None = None
) -> dict:
    """Preserve both complete pin maps; an explicit request owns latest choice."""
    if checked_in["release_repository"] != published["release_repository"]:
        refuse("checked-in and published release repositories disagree")
    checked = {pin["identity"]: pin for pin in checked_in["releases"]}
    served = {pin["identity"]: pin for pin in published["releases"]}
    if explicit is not None:
        selected = explicit
    elif all(served.get(identity) == pin for identity, pin in checked.items()):
        # Includes equal maps: an ordinary rebuild keeps the live latest value.
        selected = published
    elif all(checked.get(identity) == pin for identity, pin in served.items()):
        selected = checked_in
    else:
        refuse("checked-in and published pin maps diverge; neither preserves both")
    require_append_only(selected, [checked_in, published])
    return selected


def green_cell_count(pin: dict, role: str) -> int:
    value = pin["counts"].get("green_cell_count")
    if not isinstance(value, int) or isinstance(value, bool) or value < 0:
        refuse(f"{role} build {pin['identity']} records no green_cell_count")
    return value


def parse_measurement_time(value: object, source: str) -> datetime:
    """An RFC 3339 time with a zone, as the reducer records latest_result_time."""
    if not isinstance(value, str):
        refuse(f"{source} is not an RFC 3339 timestamp")
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError as error:
        refuse(f"{source} is not an RFC 3339 timestamp: {error}")
    if parsed.tzinfo is None:
        refuse(f"{source} has no time zone")
    return parsed


def load_site_summary_cells(path: Path, role: str) -> list[object]:
    """Read a site summary's cell list, refusing an unreadable summary by name."""
    try:
        with gzip.open(path, "rb") as stream:
            summary = json.loads(stream.read())
    except (
        OSError,
        EOFError,
        zlib.error,
        UnicodeDecodeError,
        json.JSONDecodeError,
    ) as error:
        refuse(f"cannot read the {role} site summary {path}: {error}")
    cells = summary.get("cells") if isinstance(summary, dict) else None
    if not isinstance(cells, list):
        refuse(f"the {role} site summary {path} has no cell list")
    return cells


def json_object(value: object) -> dict[str, object] | None:
    return cast("dict[str, object]", value) if isinstance(value, dict) else None


def json_list(value: object) -> list[object] | None:
    return cast("list[object]", value) if isinstance(value, list) else None


def cell_identity(cell: dict[str, object], source: str) -> tuple[str, ...]:
    identity = []
    for field in CELL_IDENTITY_FIELDS:
        value = cell.get(field)
        if not isinstance(value, str) or not value:
            refuse(f"{source} has no {field}")
        identity.append(value)
    return tuple(identity)


def summary_population(path: Path, role: str) -> dict[tuple[str, ...], bool]:
    """Map each site summary cell's identity to whether it is applicable: its
    never_run_by_policy is false. Applicable cells, whatever their state, are
    the population the page's headline counts."""
    population: dict[tuple[str, ...], bool] = {}
    for index, value in enumerate(load_site_summary_cells(path, role)):
        source = f"the {role} site summary cell {index}"
        cell = json_object(value)
        if cell is None:
            refuse(f"{source} is not an object")
        policy = cell.get("never_run_by_policy")
        if not isinstance(policy, bool):
            refuse(f"{source} has no boolean never_run_by_policy")
        identity = cell_identity(cell, source)
        if identity in population:
            refuse(f"the {role} site summary lists cell {'/'.join(identity)} twice")
        population[identity] = not policy
    return population


def catalogue_population(payload: bytes, source: str) -> dict[tuple[str, ...], bool]:
    """Map each cells.json cell's identity to whether its status is applicable."""
    try:
        document: object = json.loads(payload)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        refuse(f"cannot parse {source}: {error}")
    catalogue = json_object(document)
    cells = json_list(catalogue.get("cells")) if catalogue is not None else None
    if cells is None:
        refuse(f"{source} has no cell list")
    population: dict[tuple[str, ...], bool] = {}
    for index, value in enumerate(cells):
        where = f"{source} cell {index}"
        cell = json_object(value)
        if cell is None:
            refuse(f"{where} is not an object")
        status = cell.get("status")
        if not isinstance(status, str) or status not in CATALOGUE_STATUS_APPLICABLE:
            refuse(
                f"{where} has status {status!r}, which this publisher reads as "
                "neither applicable (green, red) nor not-applicable; teach it the "
                "new status before publishing a build that serves it"
            )
        identity = cell_identity(cell, where)
        if identity in population:
            refuse(f"{source} lists cell {'/'.join(identity)} twice")
        population[identity] = CATALOGUE_STATUS_APPLICABLE[status]
    return population


def population_difference(
    served: dict[tuple[str, ...], bool], expected: dict[tuple[str, ...], bool]
) -> str:
    """Name how a served population differs from the catalogue's, a few cells
    of each kind."""
    kinds = (
        ("missing from the page", sorted(set(expected) - set(served))),
        ("not in cells.json", sorted(set(served) - set(expected))),
        (
            "applicable on one side only",
            sorted(
                key
                for key in set(served) & set(expected)
                if served[key] != expected[key]
            ),
        ),
    )
    parts = []
    for label, cells in kinds:
        if cells:
            shown = ", ".join("/".join(cell) for cell in cells[:3])
            more = f" and {len(cells) - 3} more" if len(cells) > 3 else ""
            parts.append(f"{len(cells)} {label} ({shown}{more})")
    return "; ".join(parts)


def git_run(root: Path, *arguments: str) -> subprocess.CompletedProcess[bytes]:
    """Run git in root on the repository's own commit objects. Replace refs are
    off for every call; require_full_history refuses a shallow history and a
    graft file, git's other two ways of rewriting commit parents."""
    try:
        return subprocess.run(
            ["git", "--no-replace-objects", *arguments],
            cwd=root,
            check=False,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
    except OSError as error:
        refuse(f"cannot run git in {root}: {error}")


def require_full_history(root: Path, purpose: str, subject: str) -> None:
    """Refuse unless root (resolved) is the top level of a Git repository whose
    whole commit graph git reports from its own commit objects. Run in an
    untracked directory inside an enclosing checkout, git would otherwise find
    that repository and answer for it."""
    if not root.is_dir():
        refuse(f"full git history is required {purpose}: {root} is not a directory")
    toplevel = git_run(root, "rev-parse", "--show-toplevel")
    if toplevel.returncode != 0:
        refuse(f"full git history is required {purpose}")
    if Path(toplevel.stdout.decode().strip()).resolve() != root:
        refuse(
            f"{subject} repository root is not the repository "
            f"top level: {toplevel.stdout.decode(errors='replace').strip()}"
        )
    shallow = git_run(root, "rev-parse", "--is-shallow-repository")
    if shallow.returncode != 0 or shallow.stdout.strip() != b"false":
        refuse(f"full git history is required {purpose}")
    grafts = git_run(root, "rev-parse", "--git-path", "info/grafts")
    if grafts.returncode != 0 or os.path.lexists(
        root / grafts.stdout.decode(errors="replace").strip()
    ):
        refuse(
            f"{subject} repository has a commit graft file, which rewrites "
            f"commit parents; full git history is required {purpose}"
        )


def resolve_commit(root: Path, name: str) -> str | None:
    """The commit name peels to in root, or None when it names none. A full
    commit name resolves to itself; a tag object resolves to another name."""
    resolved = git_run(root, "rev-parse", "--verify", "--quiet", f"{name}^{{commit}}")
    value = resolved.stdout.decode(errors="replace").strip()
    if resolved.returncode != 0 or COMMIT_PATTERN.fullmatch(value) is None:
        return None
    return value


def is_ancestor(root: Path, ancestor: str, descendant: str) -> bool:
    """Whether ancestor is descendant or one of its ancestors."""
    result = git_run(root, "merge-base", "--is-ancestor", ancestor, descendant)
    if result.returncode not in (0, 1):
        refuse(
            f"cannot compare commits {ancestor} and {descendant}: "
            f"{result.stderr.decode(errors='replace').strip()}"
        )
    return result.returncode == 0


def pinned_provenance(
    path: Path, pin: dict[str, object], role: str
) -> dict[str, object] | None:
    """The provenance object of the build.json at path, once its bytes are
    proved to be the ones pin records (build_sha256); None when it records no
    provenance object."""
    try:
        payload = path.read_bytes()
    except OSError as error:
        refuse(f"cannot read the {role} build.json {path}: {error}")
    if hashlib.sha256(payload).hexdigest() != pin["build_sha256"]:
        refuse(f"{role} build.json disagrees with its pin {pin['identity']}")
    try:
        build: object = json.loads(payload)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        refuse(f"cannot parse the {role} build.json {path}: {error}")
    manifest = json_object(build)
    return json_object(manifest.get("provenance")) if manifest is not None else None


def require_catalogue(
    candidate_pin: dict[str, object],
    served_pin: dict[str, object],
    candidate_tree: Path,
    served_build: Path,
    floor: str,
    repository_root: Path,
    keep: str,
) -> str:
    """Refuse a never-published build unless it serves exactly the population
    of cells.json at the Hermit commit its verified provenance names, and that
    commit lies on the dispatched line (repository_root's HEAD) at or after both
    the builder pin's reviewed hermit_commit (floor) and the served build's
    commit. The served build's commit bounds it only when the served build
    records one on this line: a rollback to a build from before the line leaves
    the floor alone, and the result says so."""
    identity = candidate_pin["identity"]
    root = repository_root.resolve()
    purpose = "to judge a new build's Hermit commit"
    require_full_history(root, purpose, "catalogue")
    head = resolve_commit(root, "HEAD")
    if head is None:
        refuse(f"the catalogue repository has no HEAD commit {purpose}")
    if resolve_commit(root, floor) != floor or not is_ancestor(root, floor, head):
        refuse(
            f"the builder pin's hermit_commit {floor} is not on the dispatched line "
            f"{head}; the pin is broken, not stale: point parent_commit and "
            "hermit_commit at a reviewed pair on this line"
        )

    provenance = pinned_provenance(
        candidate_tree / "build.json", candidate_pin, "candidate latest"
    )
    commit = provenance.get("hermit_commit") if provenance is not None else None
    if not isinstance(commit, str) or COMMIT_PATTERN.fullmatch(commit) is None:
        refuse(
            f"candidate latest build {identity} records no full lowercase "
            f"provenance hermit_commit, so its catalogue cannot be named{keep}"
        )
    if resolve_commit(root, commit) != commit:
        refuse(
            f"candidate latest build {identity} names hermit {commit}, which is "
            f"not a commit in the dispatched repository{keep}"
        )
    if not is_ancestor(root, commit, head):
        refuse(
            f"candidate latest build {identity} names hermit {commit}, which is "
            f"not on the dispatched line {head}{keep}"
        )
    if not is_ancestor(root, floor, commit):
        refuse(
            f"candidate latest build {identity} names hermit {commit}, which is "
            f"not at or after the builder pin's reviewed hermit_commit {floor}{keep}"
        )

    served = pinned_provenance(served_build, served_pin, "served latest")
    served_commit = served.get("hermit_commit") if served is not None else None
    if (
        not isinstance(served_commit, str)
        or COMMIT_PATTERN.fullmatch(served_commit) is None
    ):
        bound = (
            f"the served build {served_pin['identity']} records no hermit_commit, "
            "so the builder pin's floor alone bounds the catalogue"
        )
    elif resolve_commit(root, served_commit) != served_commit or not is_ancestor(
        root, served_commit, head
    ):
        bound = (
            f"the served build's hermit {served_commit} is not on the dispatched "
            "line, so the builder pin's floor alone bounds the catalogue"
        )
    elif not is_ancestor(root, served_commit, commit):
        refuse(
            f"candidate latest build {identity} names hermit {commit}, which is "
            f"not at or after the served build's hermit {served_commit}; publishing "
            "it would take the page's catalogue backwards. Build from a Hermit "
            f"commit at or after {served_commit}; a manual rebuild builds the "
            f"builder pin's hermit_commit ({floor}), so bump the pin's "
            "parent_commit and hermit_commit together past it first" + keep
        )
    else:
        bound = f"at or after the served build's hermit {served_commit}"

    source = f"{CATALOGUE_PATH} at hermit {commit}"
    blob = git_run(root, "cat-file", "blob", f"{commit}:{CATALOGUE_PATH}")
    if blob.returncode != 0:
        refuse(f"cannot read {source}: {blob.stderr.decode(errors='replace').strip()}")
    expected = catalogue_population(blob.stdout, source)
    population = summary_population(candidate_tree / SITE_SUMMARY_PATH, "candidate")
    if population != expected:
        refuse(
            f"candidate latest build {identity} serves cells that differ from "
            f"{source}: {population_difference(population, expected)}{keep}"
        )
    return (
        f"{sum(expected.values())} applicable cells of {len(expected)}, exactly "
        f"{source}, on the dispatched line {head} at or after the builder pin's "
        f"{floor}; {bound}"
    )


def site_summary_measurements(path: Path, role: str) -> tuple[int, datetime | None]:
    """Return a site summary's cells whose latest result is a pass, and the
    newest latest_result_time among measured cells (a non-null latest_result),
    the cells the page's "Latest selected measurement" reads; None when no
    measured cell records one."""
    passes = 0
    newest = None
    for index, cell in enumerate(load_site_summary_cells(path, role)):
        if not isinstance(cell, dict):
            refuse(f"the {role} site summary cell {index} is not an object")
        result = cell.get("latest_result")
        if result == "pass":
            passes += 1
        recorded = cell.get("latest_result_time")
        if result is not None and recorded is not None:
            when = parse_measurement_time(
                recorded, f"the {role} site summary cell {index} latest_result_time"
            )
            newest = when if newest is None or when > newest else newest
    return passes, newest


def require_publishable(
    proposed: dict,
    published: dict,
    candidate_tree: Path,
    served_summary: Path,
    served_build: Path,
    source_floor: str,
    repository_root: Path,
) -> str:
    """Refuse a change of the served latest build that would publish a broken
    page; the served page then stays as it is.

    The gate applies whenever the latest identity changes, through a fresh
    rebuild or an explicit registry handoff alike:
    - the new latest build must have green cells, and the site summary it
      serves must count exactly the green cells its pin records;
    - it must keep at least MIN_GREEN_KEPT of the served latest build's green
      cells;
    - a build that was never published before must record a measurement time,
      and its newest one must not be older than the newest the served page
      shows;
    - a build that was never published before must serve exactly the cells of
      hermit's cells.json at the Hermit commit its own verified build.json
      names, each applicable exactly when its status is (require_catalogue):
      the page's headline denominator is derived, not declared. That commit
      must be on the dispatched line at or after the builder pin's reviewed
      hermit_commit (source_floor) and the served build's commit.
    Restoring an already-published build (a rollback) is judged by the first
    two rules: its measurement times, population and commit are fixed
    historical facts.
    """
    new_identity = proposed["latest_identity"]
    old_identity = published["latest_identity"]
    if new_identity == old_identity:
        return f"latest stays {new_identity}; the served build is not replaced"
    new_pin = next(
        pin for pin in proposed["releases"] if pin["identity"] == new_identity
    )
    old_pin = next(
        pin for pin in published["releases"] if pin["identity"] == old_identity
    )
    new_green = green_cell_count(new_pin, "candidate latest")
    old_green = green_cell_count(old_pin, "served latest")
    passes, newest = site_summary_measurements(
        candidate_tree / SITE_SUMMARY_PATH, "candidate"
    )
    if passes != new_green:
        refuse(
            f"candidate latest build {new_identity} serves {passes} passing cells "
            f"but its pin records {new_green} green cells"
        )
    keep = f"; keeping the served latest build {old_identity}"
    if new_green == 0:
        refuse(f"candidate latest build {new_identity} has 0 green cells{keep}")
    numerator, denominator = MIN_GREEN_KEPT
    if new_green * denominator < old_green * numerator:
        refuse(
            f"candidate latest build {new_identity} has {new_green} green cells, "
            f"fewer than {numerator}/{denominator} of the served build's "
            f"{old_green}{keep}"
        )
    if any(pin["identity"] == new_identity for pin in published["releases"]):
        return (
            f"restoring published build {new_identity}: {new_green} green cells "
            f"against the served {old_green}"
        )
    if newest is None:
        refuse(
            f"candidate latest build {new_identity} records no measurement time "
            f"(its page would read 'Latest selected measurement: Not recorded'){keep}"
        )
    _, served_newest = site_summary_measurements(served_summary, "served")
    if served_newest is None:
        compared = "the served page records no measurement time"
    elif newest < served_newest:
        refuse(
            f"candidate latest build {new_identity}'s newest measurement "
            f"{newest.isoformat()} is older than the served page's "
            f"{served_newest.isoformat()}{keep}"
        )
    else:
        compared = f"the served page's newest is {served_newest.isoformat()}"
    catalogue = require_catalogue(
        new_pin,
        old_pin,
        candidate_tree,
        served_build,
        source_floor,
        repository_root,
        keep,
    )
    return (
        f"new build {new_identity}: {new_green} green cells against the served "
        f"{old_green}; newest measurement {newest.isoformat()}; {compared}; "
        f"{catalogue}"
    )


def load_historical_registries(path: Path, repository_root: Path) -> list[dict]:
    root = repository_root.resolve()
    try:
        relative = path.resolve().relative_to(root).as_posix()
    except (OSError, ValueError) as error:
        refuse(f"release-pin registry is outside the repository: {error}")

    # The root must BE this repository, and the registry must be a
    # tracked path in it: git run in an untracked directory inside an
    # enclosing checkout otherwise finds that repository, lists no
    # history for the untracked path, and the gate below silently
    # verifies against 0 historical versions.
    require_full_history(
        root, "to preserve published release pins", "release-pin registry"
    )
    tracked = git_run(root, "ls-files", "--error-unmatch", "--", relative)
    if tracked.returncode != 0:
        refuse(
            f"release-pin registry is not tracked in the repository: {relative}"
        )

    parent = git_run(root, "rev-parse", "--verify", "HEAD^")
    if parent.returncode != 0:
        return []
    history = git_run(
        root,
        "log",
        "--first-parent",
        "--format=%H",
        "--diff-filter=AM",
        "HEAD^",
        "--",
        relative,
    )
    if history.returncode != 0:
        refuse(
            f"cannot list historical release-pin registries: {history.stderr.decode(errors='replace')}"
        )

    registries = []
    for commit in history.stdout.decode().splitlines():
        if len(commit) not in (40, 64) or any(
            character not in "0123456789abcdef" for character in commit
        ):
            refuse("git returned an invalid historical registry commit")
        object_name = f"{commit}:{relative}"
        exists = git_run(root, "cat-file", "-e", object_name)
        if exists.returncode != 0:
            refuse(f"historical registry object is missing at {commit}")
        shown = git_run(root, "show", object_name)
        if shown.returncode != 0:
            refuse(f"cannot read historical release-pin registry at {commit}")
        registries.append(
            load_registry_bytes(
                shown.stdout,
                f"{commit}:{relative}",
                require_plain_latest_title=False,
            )
        )
    return registries


MODE = sys.argv[1] if len(sys.argv) > 1 else ""
if MODE == "extract":
    if len(sys.argv) != 6:
        refuse(
            "extract mode requires archive, target, release-pin registry, "
            "and release index"
        )
    ARCHIVE = Path(sys.argv[2])
    TARGET = Path(sys.argv[3])
    try:
        release_index = int(sys.argv[5])
    except ValueError:
        refuse("release index is not an integer")
    registry = load_registry(Path(sys.argv[4]))
    releases = registry["releases"]
    if release_index < 0 or release_index >= len(releases):
        refuse("release index is out of bounds")
    PIN = releases[release_index]
    IDENTITY = PIN["identity"]
    BUILD_SHA256 = PIN["build_sha256"]
    MANIFEST_TREE_SHA256 = PIN["manifest_tree_sha256"]
    ARTIFACTS_SHA256 = PIN["artifacts_sha256"]
    CONTENT_TREE_SHA256 = PIN["content_tree_sha256"]
    MODE_SHA256 = PIN["mode_sha256"]
    RECURSIVE_IDENTITY_SHA256 = PIN["recursive_identity_sha256"]
    FILE_COUNT = PIN["file_count"]
    FILE_BYTES = PIN["file_bytes"]
    DIRECTORIES = tuple(PIN["directories"])
    EXPECTED_COUNTS = PIN["counts"]
elif MODE not in (
    "finalize",
    "retain",
    "validate",
    "describe",
    "validate-update",
    "select-registry",
    "check-retention",
    "check-publishable",
):
    refuse(
        "expected validate, validate-update, select-registry, describe, extract, "
        "check-retention, check-publishable, retain, or finalize mode"
    )


def canonical(value: object) -> bytes:
    return json.dumps(
        value, sort_keys=True, separators=(",", ":"), allow_nan=False
    ).encode()


def digest(value: object) -> str:
    return hashlib.sha256(canonical(value)).hexdigest()


def tree_inventory(root: Path) -> tuple[tuple[str, str, int, int, str], ...]:
    try:
        root_metadata = root.stat(follow_symlinks=False)
    except OSError as error:
        refuse(f"cannot inspect published tree root {root}: {error}")
    if not stat.S_ISDIR(root_metadata.st_mode):
        refuse(f"published tree root is not a regular directory: {root}")

    inventory = []
    for path in [root, *sorted(root.rglob("*"))]:
        relative = "" if path == root else path.relative_to(root).as_posix()
        metadata = path.stat(follow_symlinks=False)
        mode = stat.S_IMODE(metadata.st_mode)
        if stat.S_ISDIR(metadata.st_mode):
            inventory.append((relative, "d", mode, 0, ""))
            continue
        if not stat.S_ISREG(metadata.st_mode):
            refuse(f"published tree contains a link or special file: {relative!r}")

        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        size = 0
        sha256 = hashlib.sha256()
        with os.fdopen(descriptor, "rb") as source:
            opened = os.fstat(source.fileno())
            if not stat.S_ISREG(opened.st_mode):
                refuse(f"published tree file is not regular: {relative!r}")
            while chunk := source.read(1 << 20):
                size += len(chunk)
                sha256.update(chunk)
        inventory.append((relative, "f", mode, size, sha256.hexdigest()))
    return tuple(inventory)


def tree_measurements(root: Path) -> dict[str, object]:
    inventory = tree_inventory(root)
    files = [row for row in inventory if row[1] == "f"]

    content = hashlib.sha256()
    for relative, _, _, _, file_sha256 in files:
        content.update(file_sha256.encode())
        content.update(b"  ./")
        content.update(relative.encode())
        content.update(b"\n")

    mode_rows = [
        f"{relative}\t{kind}\t{mode:o}\n" for relative, kind, mode, _, _ in inventory
    ]
    identity_rows = [
        f"{relative}\t{kind}\t{mode:o}\t{file_sha256}\n"
        for relative, kind, mode, _, file_sha256 in inventory
    ]
    return {
        "content_tree_sha256": content.hexdigest(),
        "file_bytes": sum(row[3] for row in files),
        "file_count": len(files),
        "mode_sha256": hashlib.sha256("".join(sorted(mode_rows)).encode()).hexdigest(),
        "recursive_identity_sha256": hashlib.sha256(
            "".join(identity_rows).encode()
        ).hexdigest(),
    }


def verify_pinned_tree(root: Path, pin: dict) -> None:
    observed = tree_measurements(root)
    for field in (
        "content_tree_sha256",
        "file_bytes",
        "file_count",
        "mode_sha256",
        "recursive_identity_sha256",
    ):
        if observed[field] != pin[field]:
            refuse(f"retained tree {pin['identity']} disagrees with its {field} pin")


def copy_regular_tree(source_root: Path, destination_root: Path) -> None:
    if destination_root.exists() or destination_root.is_symlink():
        refuse(f"publication destination already exists: {destination_root}")

    source_entries = [source_root, *sorted(source_root.rglob("*"))]
    source_directories = []
    source_files = []
    for source in source_entries:
        metadata = source.stat(follow_symlinks=False)
        if stat.S_ISDIR(metadata.st_mode):
            source_directories.append(source)
        elif stat.S_ISREG(metadata.st_mode):
            source_files.append(source)
        else:
            relative = source.relative_to(source_root).as_posix()
            refuse(f"cannot copy link or special publication path: {relative!r}")

    destination_root.mkdir(mode=0o700)
    for source in sorted(
        source_directories[1:],
        key=lambda path: (
            len(path.relative_to(source_root).parts),
            path.relative_to(source_root).as_posix(),
        ),
    ):
        relative = source.relative_to(source_root)
        (destination_root / relative).mkdir(mode=0o700)

    for source in source_files:
        relative = source.relative_to(source_root)
        destination = destination_root / relative
        source_descriptor = os.open(source, os.O_RDONLY | os.O_NOFOLLOW)
        destination_descriptor = os.open(
            destination,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
            0o400,
        )
        with (
            os.fdopen(source_descriptor, "rb") as input_file,
            os.fdopen(destination_descriptor, "wb") as output_file,
        ):
            opened = os.fstat(input_file.fileno())
            if not stat.S_ISREG(opened.st_mode):
                refuse(f"copy source is not a regular file: {relative.as_posix()!r}")
            while chunk := input_file.read(1 << 20):
                output_file.write(chunk)
        os.chmod(
            destination,
            stat.S_IMODE(opened.st_mode),
            follow_symlinks=False,
        )

    for source in sorted(
        source_directories,
        key=lambda path: len(path.relative_to(source_root).parts),
        reverse=True,
    ):
        relative = source.relative_to(source_root)
        destination = (
            destination_root if not relative.parts else destination_root / relative
        )
        source_mode = stat.S_IMODE(source.stat(follow_symlinks=False).st_mode)
        os.chmod(destination, source_mode, follow_symlinks=False)


def reject_duplicate_config_key(pairs: list[tuple[str, object]]) -> dict:
    value = {}
    for key, member in pairs:
        if key in value:
            refuse(f"builder config contains duplicate object key {key!r}")
        value[key] = member
    return value


def parse_utc_timestamp(value: object, source: str) -> datetime:
    if not isinstance(value, str) or UTC_TIMESTAMP_PATTERN.fullmatch(value) is None:
        refuse(f"{source} is not a UTC timestamp like 2026-10-04T08:00:00Z")
    try:
        parsed = datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ")
    except ValueError as error:
        refuse(f"{source} is not a valid UTC timestamp: {error}")
    return parsed.replace(tzinfo=timezone.utc)


def load_builder_config(path: Path) -> object:
    """Read the builder config strictly: duplicate keys refuse by name."""
    try:
        return json.loads(
            path.read_bytes(), object_pairs_hook=reject_duplicate_config_key
        )
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        refuse(f"cannot read builder config {path}: {error}")


def load_source_floor(path: Path) -> str:
    """The reviewed builder pin's hermit_commit. A manual rebuild builds from
    exactly this commit, and no new build may publish the catalogue of a Hermit
    commit before it. Schema 3 declares no applicable population: the gate
    derives it from cells.json at each new build's own hermit_commit."""
    config = json_object(load_builder_config(path))
    schema = config.get("schema") if config is not None else None
    if schema != BUILDER_CONFIG_SCHEMA:
        refuse(
            f"builder config schema is {schema!r}, not {BUILDER_CONFIG_SCHEMA}; "
            "schema 3 drops applicable_cell_count, which the publication gate "
            "derives from cells.json at each new build's hermit_commit"
        )
    value = config.get("hermit_commit") if config is not None else None
    if not isinstance(value, str) or COMMIT_PATTERN.fullmatch(value) is None:
        refuse("builder config hermit_commit is not a full lowercase commit")
    return value


def load_retention(path: Path) -> dict:
    config = load_builder_config(path)
    retention = config.get("retention") if isinstance(config, dict) else None
    if not isinstance(retention, dict) or set(retention) != RETENTION_FIELDS:
        refuse("builder config retention fields are not exact")
    if retention["rule"] != RETENTION_RULE:
        refuse("builder config retention rule is not the rule this publisher applies")
    for field in ("budget_bytes", "max_builds"):
        value = retention[field]
        if not isinstance(value, int) or isinstance(value, bool) or value <= 0:
            refuse(f"builder config retention {field} is not a positive integer")
    parse_utc_timestamp(retention["not_before"], "builder config retention not_before")
    return retention


def load_release_dates(registry: dict, metadata_root: Path) -> dict[str, str]:
    """Read each pin's GitHub release publication time, bound to its tag."""
    if not metadata_root.is_dir() or metadata_root.is_symlink():
        refuse("release metadata root is not a regular directory")
    published = {}
    for pin in registry["releases"]:
        path = metadata_root / f"{pin['identity']}.json"
        try:
            release = json.loads(path.read_bytes())
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
            refuse(f"cannot read release metadata for {pin['identity']}: {error}")
        if (
            not isinstance(release, dict)
            or release.get("tag_name") != pin["tag"]
            or release.get("name") != pin["release_title"]
            or release.get("draft") is not False
            or release.get("prerelease") is not False
        ):
            refuse(f"release metadata disagrees with the pin {pin['identity']}")
        value = release.get("published_at")
        parse_utc_timestamp(value, f"release {pin['tag']} published_at")
        published[pin["identity"]] = value
    return published


def retention_plan(
    registry: dict, metadata_root: Path, retention: dict
) -> tuple[int, list[tuple[int, dict, str]]]:
    """Return N and the kept (registry index, pin, published_at), newest first."""
    published = load_release_dates(registry, metadata_root)
    releases = registry["releases"]
    latest_identity = registry["latest_identity"]
    latest_index = next(
        index for index, pin in enumerate(releases) if pin["identity"] == latest_identity
    )
    latest_pin = releases[latest_index]
    limit = max(
        1,
        min(
            retention["max_builds"],
            retention["budget_bytes"] // latest_pin["file_bytes"],
        ),
    )
    # Fixed-width UTC timestamps order correctly as strings; identity breaks ties.
    eligible = sorted(
        (
            index
            for index, pin in enumerate(releases)
            if pin["identity"] != latest_identity
            and published[pin["identity"]] >= retention["not_before"]
        ),
        key=lambda index: (published[releases[index]["identity"]], releases[index]["identity"]),
        reverse=True,
    )
    kept = [latest_index, *eligible[: limit - 1]]
    kept.sort(
        key=lambda index: (published[releases[index]["identity"]], releases[index]["identity"]),
        reverse=True,
    )
    return limit, [
        (index, releases[index], published[releases[index]["identity"]])
        for index in kept
    ]


def eastern_time(value: str) -> str:
    moment = parse_utc_timestamp(value, "publication time")
    try:
        zone = ZoneInfo("America/New_York")
    except Exception as error:  # zoneinfo raises several types for missing data
        refuse(f"cannot load the America/New_York time zone: {error}")
    return moment.astimezone(zone).strftime("%Y-%m-%d %H:%M ET")


def megabytes(value: int) -> str:
    return f"{value / 1_000_000:.1f} MB"


def build_hermit_main_commit(tree: Path, pin: dict[str, object]) -> str | None:
    """Read the Hermit main commit a build recorded, from its verified build.json."""
    provenance = pinned_provenance(tree / "build.json", pin, "retained")
    value = provenance.get("hermit_main_commit") if provenance is not None else None
    if isinstance(value, str) and COMMIT_PATTERN.fullmatch(value):
        return value
    return None


def builds_index_html(
    registry: dict,
    retention: dict,
    limit: int,
    kept: list[tuple[int, dict, str]],
    commits: dict[str, str | None],
) -> bytes:
    repository = registry["release_repository"]
    latest_identity = registry["latest_identity"]
    latest_pin = next(
        pin for _, pin, _ in kept if pin["identity"] == latest_identity
    )
    escape = html.escape
    rows = []
    for _, pin, published in kept:
        identity = pin["identity"]
        commit = commits[identity]
        commit_cell = (
            f'<a href="https://github.com/{escape(repository)}/commit/{commit}">'
            f"<code>{commit[:12]}</code></a>"
            if commit
            else "not recorded"
        )
        marker = " (latest)" if identity == latest_identity else ""
        rows.append(
            "<tr>"
            f"<td>{escape(eastern_time(published))}</td>"
            f"<td>{commit_cell}</td>"
            f'<td class="number">{escape(megabytes(pin["file_bytes"]))}</td>'
            f'<td class="number">{pin["file_count"]:,}</td>'
            f'<td><a href="../{identity}/"><code>{identity[:12]}</code></a>{marker}</td>'
            f'<td><a href="https://github.com/{escape(repository)}/releases/tag/'
            f'{escape(pin["tag"])}">release</a></td>'
            "</tr>"
        )
    kept_bytes = sum(pin["file_bytes"] for _, pin, _ in kept)
    if len(kept) == 1:
        holding = (
            "This site keeps 1 compatibility website build. It is a complete copy "
            "of the website as it was published, and it holds "
            f"{escape(megabytes(kept_bytes))}."
        )
    else:
        holding = (
            f"This site keeps {len(kept)} compatibility website builds, newest "
            "first. Each one is a complete copy of the website as it was "
            f"published, and together they hold {escape(megabytes(kept_bytes))}."
        )
    page = f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Hermit compatibility website builds</title>
<style>
body {{ font-family: system-ui, sans-serif; margin: 2rem auto; max-width: 64rem; padding: 0 1rem; line-height: 1.5; color: #1f2328; }}
table {{ border-collapse: collapse; width: 100%; }}
th, td {{ border-bottom: 1px solid #d0d7de; padding: 0.4rem 0.6rem; text-align: left; }}
td.number {{ text-align: right; }}
code {{ font-size: 0.95em; }}
</style>
</head>
<body>
<p><a href="../../">Hermetic Infra</a> &middot; <a href="../latest/">Latest compatibility scorecard</a></p>
<h1>Compatibility website builds</h1>
<p>{holding}</p>
<p>Retention rule: {escape(retention["rule"])}</p>
<p>Here the budget is {escape(megabytes(retention["budget_bytes"]))}, max_builds is {retention["max_builds"]}, and the latest build holds {escape(megabytes(latest_pin["file_bytes"]))}, so N = {limit}. N uses only the latest build's size, so the kept builds together can hold more or less than the budget, and the extra <a href="../latest/">latest</a> copy of the newest build is not counted. Apart from the latest build, builds published before {escape(eastern_time(retention["not_before"]))} are not kept here.</p>
<p>All {len(registry["releases"])} builds, including those not kept here, are listed in <a href="../{REGISTRY_FILE}">{REGISTRY_FILE}</a> and stay downloadable from <a href="https://github.com/{escape(repository)}/releases">the GitHub releases</a>.</p>
<table>
<thead><tr><th>Published</th><th>Hermit main</th><th>Size</th><th>Files</th><th>Build</th><th>Release</th></tr></thead>
<tbody>
{chr(10).join(rows)}
</tbody>
</table>
</body>
</html>
"""
    return page.encode()


def finalize_publication(
    registry: dict,
    publication_root: Path,
    metadata_root: Path,
    retention: dict,
) -> tuple[int, list[tuple[int, dict, str]]]:
    latest_identity = registry["latest_identity"]
    limit, kept = retention_plan(registry, metadata_root, retention)
    kept_pins = [pin for _, pin, _ in kept]
    identities = sorted(pin["identity"] for pin in kept_pins)
    if not publication_root.is_dir() or publication_root.is_symlink():
        refuse("compatibility publication root is not a regular directory")
    observed_children = sorted(path.name for path in publication_root.iterdir())
    if observed_children != identities:
        refuse(
            "retained publication paths do not exactly match the release "
            "registry's retention plan"
        )

    for pin in kept_pins:
        verify_pinned_tree(publication_root / pin["identity"], pin)

    pinned_latest = publication_root / latest_identity
    latest = publication_root / "latest"
    pinned_inventory = tree_inventory(pinned_latest)
    copy_regular_tree(pinned_latest, latest)
    if tree_inventory(latest) != pinned_inventory:
        refuse(
            "latest copy differs from the selected pinned tree in path, type, "
            "size, content, or mode"
        )
    if sorted(path.name for path in publication_root.iterdir()) != sorted(
        [*identities, "latest"]
    ):
        refuse("final publication path inventory is not exact")
    commits = {
        pin["identity"]: build_hermit_main_commit(
            publication_root / pin["identity"], pin
        )
        for pin in kept_pins
    }
    # Nightly publication extends the same immutable registry. Publish all of
    # it beside the kept trees so the next rebuild cannot erase an earlier
    # nightly identity, including builds this site no longer serves.
    registry_path = publication_root / REGISTRY_FILE
    registry_path.write_bytes(canonical(registry) + b"\n")
    registry_path.chmod(0o444)
    builds = publication_root / BUILDS_DIRECTORY
    builds.mkdir(mode=0o700)
    index_path = builds / "index.html"
    index_path.write_bytes(
        builds_index_html(registry, retention, limit, kept, commits)
    )
    index_path.chmod(0o444)
    builds.chmod(0o555)
    if sorted(path.name for path in publication_root.iterdir()) != sorted(
        [*identities, "latest", REGISTRY_FILE, BUILDS_DIRECTORY]
    ):
        refuse("final publication path inventory is not exact")
    return limit, kept


if MODE == "describe":
    if len(sys.argv) != 3:
        refuse("describe mode requires one validated website directory")
    root = Path(sys.argv[2])
    build_bytes = (root / "build.json").read_bytes()
    build = json.loads(build_bytes, object_pairs_hook=reject_duplicate_object)
    result = tree_measurements(root)
    result.update(
        identity=build["freshness_sha256"],
        build_sha256=hashlib.sha256(build_bytes).hexdigest(),
        artifacts_sha256=build["artifacts_sha256"],
        manifest_tree_sha256=build["tree_sha256"],
        counts=build["counts"],
        directories=sorted(
            directory["path"]
            for directory in build["directories"]
            if directory["path"] != "."
        ),
    )
    print(json.dumps(result, sort_keys=True))
    raise SystemExit(0)


if MODE == "select-registry":
    if len(sys.argv) not in (5, 6):
        refuse(
            "select-registry requires checked-in, repository, published, and optional explicit registry"
        )
    checked_in, repository, published = map(Path, sys.argv[2:5])
    baseline = load_registry(checked_in)
    previous = load_registry(published)
    explicit = load_registry(Path(sys.argv[5])) if len(sys.argv) == 6 else None
    selected = select_registry(baseline, previous, explicit)
    require_append_only(
        selected,
        [baseline, previous, *load_historical_registries(checked_in, repository)],
    )
    print(json.dumps(selected, sort_keys=True, separators=(",", ":")))
    raise SystemExit(0)


if MODE == "check-publishable":
    # Run before anything public changes: before a fresh rebuild creates its
    # release, and before docs.yml assembles the pages it deploys.
    # The served summary and build.json come from the gh-pages commit the
    # published registry came from. The repository root is the dispatched
    # commit's full-history checkout: its HEAD is the line a new build's Hermit
    # commit must be on.
    if len(sys.argv) != 9:
        refuse(
            "check-publishable requires proposed registry, published registry, "
            "candidate latest tree, served latest site summary, served latest "
            "build.json, builder config, and repository root"
        )
    proposed, published = load_registry(Path(sys.argv[2])), load_registry(
        Path(sys.argv[3])
    )
    source_floor = load_source_floor(Path(sys.argv[7]))
    print(
        "publication gate passed: "
        + require_publishable(
            proposed,
            published,
            Path(sys.argv[4]),
            Path(sys.argv[5]),
            Path(sys.argv[6]),
            source_floor,
            Path(sys.argv[8]),
        )
    )
    raise SystemExit(0)


if MODE == "validate-update":
    if len(sys.argv) != 6:
        refuse(
            "validate-update requires proposed, checked-in, repository and published registries"
        )
    proposed, checked_in, repository, published = map(Path, sys.argv[2:])
    current = load_registry(proposed)
    baseline = load_registry(checked_in)
    previous = load_registry(published)
    require_append_only(
        current,
        [baseline, previous, *load_historical_registries(checked_in, repository)],
    )
    print(
        "verified nightly registry preserves checked-in and previously published identities"
    )
    raise SystemExit(0)


if MODE == "validate":
    if len(sys.argv) != 4:
        refuse("validate mode requires release-pin and repository-root paths")
    registry_path = Path(sys.argv[2])
    repository_root = Path(sys.argv[3])
    registry = load_registry(registry_path)
    historical = load_historical_registries(registry_path, repository_root)
    require_append_only(registry, historical)
    print(
        f"verified append-only release registry against {len(historical)} "
        "historical versions"
    )
    raise SystemExit(0)


if MODE == "check-retention":
    # The rebuild adapter asks here before an expensive rebuild, so one
    # function decides what retention settings, and what source floor, are
    # acceptable.
    if len(sys.argv) != 3:
        refuse("check-retention mode requires one builder-config path")
    load_retention(Path(sys.argv[2]))
    floor = load_source_floor(Path(sys.argv[2]))
    print("builder config retention is the rule this publisher applies")
    print(f"builder config hermit_commit {floor} is the reviewed floor for new builds")
    raise SystemExit(0)


if MODE == "retain":
    if len(sys.argv) != 5:
        refuse(
            "retain mode requires release-pin, release-metadata, and builder-config paths"
        )
    registry = load_registry(Path(sys.argv[2]))
    retention = load_retention(Path(sys.argv[4]))
    limit, kept = retention_plan(registry, Path(sys.argv[3]), retention)
    print(
        f"keeping {len(kept)} of {len(registry['releases'])} compatibility websites "
        f"(N = {limit}); every release asset stays published",
        file=sys.stderr,
    )
    for index, pin, _ in kept:
        print(f"{index} {pin['identity']}")
    raise SystemExit(0)


if MODE == "finalize":
    if len(sys.argv) != 6:
        refuse(
            "finalize mode requires release-pin, publication-root, release-metadata, "
            "and builder-config paths"
        )
    registry = load_registry(Path(sys.argv[2]))
    retention = load_retention(Path(sys.argv[5]))
    limit, kept = finalize_publication(
        registry, Path(sys.argv[3]), Path(sys.argv[4]), retention
    )
    print(
        f"verified {len(kept)} retained compatibility websites of "
        f"{len(registry['releases'])} released (N = {limit}); "
        f"latest is {registry['latest_identity']}"
    )
    raise SystemExit(0)


def normalized_member_name(name: str) -> str:
    path = PurePosixPath(name)
    if path.is_absolute() or ".." in path.parts:
        refuse(f"unsafe archive path {name!r}")
    parts = tuple(part for part in path.parts if part not in ("", "."))
    normalized = "/".join(parts)
    expected = "." if not normalized else f"./{normalized}"
    if name != expected:
        refuse(f"non-canonical archive path {name!r}")
    return normalized


def artifact_path(value: object) -> str:
    if not isinstance(value, str):
        refuse("manifest contains a non-string artifact path")
    path = PurePosixPath(value)
    if (
        path.is_absolute()
        or ".." in path.parts
        or len(path.parts) not in (1, 2)
        or (len(path.parts) == 2 and path.parts[0] not in DIRECTORIES)
        or value != path.as_posix()
    ):
        refuse(f"manifest contains unsafe artifact path {value!r}")
    return value


try:
    archive_metadata = ARCHIVE.stat(follow_symlinks=False)
except OSError as error:
    refuse(f"cannot inspect release archive: {error}")
if not stat.S_ISREG(archive_metadata.st_mode):
    refuse("release archive is not a regular file")
if archive_metadata.st_size != PIN["archive_bytes"]:
    refuse("release archive byte count disagrees with the pin")
archive_descriptor = os.open(ARCHIVE, os.O_RDONLY | os.O_NOFOLLOW)
archive_sha256 = hashlib.sha256()
with os.fdopen(archive_descriptor, "rb") as archive_stream:
    while chunk := archive_stream.read(1 << 20):
        archive_sha256.update(chunk)
if archive_sha256.hexdigest() != PIN["archive_sha256"]:
    refuse("release archive digest disagrees with the pin")


# Keep the alias count in sync with scripts/docs-pages-contract.rs. Copy and
# presentation are not part of the publication contract.
landing_alias = b'href="compatibility/latest/"'
landing_path = TARGET.parent.parent / "index.html"
try:
    landing_bytes = landing_path.read_bytes()
except OSError as error:
    refuse(f"cannot read the installed landing page: {error}")
if landing_bytes.count(landing_alias) != 1:
    refuse("landing page does not contain exactly one compatibility/latest link")


with tarfile.open(ARCHIVE, mode="r:gz") as archive:
    members = archive.getmembers()
    by_name = {}
    for member in members:
        name = normalized_member_name(member.name)
        if name in by_name:
            refuse(f"duplicate archive path {name!r}")
        if not member.isdir() and not member.isreg():
            refuse(f"archive path {name!r} is a link or special file")
        expected_mode = 0o555 if member.isdir() else 0o444
        if stat.S_IMODE(member.mode) != expected_mode:
            refuse(f"archive path {name!r} has mode {member.mode:o}")
        by_name[name] = member

    build_member = by_name.get("build.json")
    if build_member is None or not build_member.isreg():
        refuse("archive has no regular build.json")
    build_stream = archive.extractfile(build_member)
    if build_stream is None:
        refuse("archive build.json cannot be read")
    build_bytes = build_stream.read()
    if hashlib.sha256(build_bytes).hexdigest() != BUILD_SHA256:
        refuse("build.json digest disagrees with the reviewed build")
    try:
        manifest = json.loads(build_bytes)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        refuse(f"build.json is invalid: {error}")
    if canonical(manifest) + b"\n" != build_bytes:
        refuse("build.json is not canonical JSON plus one newline")

    expected_manifest_fields = {
        "artifacts",
        "artifacts_sha256",
        "counts",
        "directories",
        "directories_sha256",
        "freshness_sha256",
        "generator",
        "inputs",
        "provenance",
        "schema_version",
        "tree_sha256",
    }
    if not isinstance(manifest, dict) or set(manifest) != expected_manifest_fields:
        refuse("build.json field inventory is not exact")
    if manifest["schema_version"] != 1:
        refuse("build.json schema is unsupported")
    if manifest["counts"] != EXPECTED_COUNTS:
        refuse("build.json counts disagree with the reviewed build")
    if manifest["freshness_sha256"] != IDENTITY or TARGET.name != IDENTITY:
        refuse("artifact identity disagrees with the publication path")
    if manifest["tree_sha256"] != MANIFEST_TREE_SHA256:
        refuse("manifest tree digest disagrees with the reviewed build")
    if manifest["artifacts_sha256"] != ARTIFACTS_SHA256:
        refuse("artifact-list digest disagrees with the reviewed build")

    artifacts = manifest["artifacts"]
    if not isinstance(artifacts, list):
        refuse("manifest artifacts is not an array")
    paths = []
    rows = {}
    expected_row_fields = {
        "bytes",
        "content_encoding",
        "content_type",
        "path",
        "sha256",
    }
    for row in artifacts:
        if not isinstance(row, dict) or set(row) != expected_row_fields:
            refuse("manifest artifact row fields are not exact")
        path = artifact_path(row["path"])
        if (
            path == "build.json"
            or not isinstance(row["bytes"], int)
            or isinstance(row["bytes"], bool)
            or row["bytes"] < 0
            or not isinstance(row["sha256"], str)
            or len(row["sha256"]) != 64
        ):
            refuse(f"manifest artifact row is invalid: {path!r}")
        try:
            bytes.fromhex(row["sha256"])
        except ValueError:
            refuse(f"manifest artifact digest is invalid: {path!r}")
        paths.append(path)
        rows[path] = row
    if paths != sorted(set(paths)) or len(rows) != FILE_COUNT - 1:
        refuse("manifest artifact inventory is not sorted, unique, and exact")
    if digest(artifacts) != ARTIFACTS_SHA256:
        refuse("artifact-list digest disagrees with its rows")

    grouped = {".": []}
    grouped.update({directory: [] for directory in DIRECTORIES})
    for row in artifacts:
        parts = PurePosixPath(row["path"]).parts
        grouped["." if len(parts) == 1 else parts[0]].append(row)
    directories = [
        {
            "artifacts_sha256": digest(grouped[directory]),
            "file_count": len(grouped[directory]),
            "path": directory,
        }
        for directory in sorted(grouped)
    ]
    if manifest["directories"] != directories:
        refuse("manifest directory inventory disagrees with artifact rows")
    if manifest["directories_sha256"] != digest(directories):
        refuse("manifest directory digest disagrees with its rows")
    if (
        digest(
            {
                "artifacts_sha256": manifest["artifacts_sha256"],
                "directories_sha256": manifest["directories_sha256"],
            }
        )
        != MANIFEST_TREE_SHA256
    ):
        refuse("manifest tree digest disagrees with its inventories")

    expected_names = {"", "build.json", *DIRECTORIES, *paths}
    if set(by_name) != expected_names or len(members) != PIN["archive_member_count"]:
        refuse("archive member inventory disagrees with build.json")
    for directory in ("", *DIRECTORIES):
        if not by_name[directory].isdir():
            refuse(f"archive directory is not a directory: {directory!r}")
    for path in ("build.json", *paths):
        if not by_name[path].isreg():
            refuse(f"archive file is not regular: {path!r}")

    if TARGET.exists() or TARGET.is_symlink():
        refuse("publication target already exists")
    publication_root = TARGET.parent
    if publication_root.exists():
        if not publication_root.is_dir() or publication_root.is_symlink():
            refuse("compatibility publication root is not a regular directory")
    else:
        if not publication_root.parent.is_dir() or publication_root.parent.is_symlink():
            refuse("documentation target is not a regular directory")
        publication_root.mkdir()
        os.chmod(publication_root, 0o755, follow_symlinks=False)
    TARGET.mkdir(mode=0o700)
    for directory in sorted(DIRECTORIES):
        (TARGET / directory).mkdir(mode=0o700)

    observed = {}
    for path in ("build.json", *paths):
        member = by_name[path]
        source = archive.extractfile(member)
        if source is None:
            refuse(f"archive file cannot be read: {path!r}")
        destination = TARGET.joinpath(*PurePosixPath(path).parts)
        descriptor = os.open(
            destination,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
            0o400,
        )
        size = 0
        sha256 = hashlib.sha256()
        with os.fdopen(descriptor, "wb") as output:
            while chunk := source.read(1 << 20):
                output.write(chunk)
                size += len(chunk)
                sha256.update(chunk)
        os.chmod(destination, 0o444, follow_symlinks=False)
        observed[path] = (size, sha256.hexdigest())

    if observed["build.json"] != (len(build_bytes), BUILD_SHA256):
        refuse("extracted build.json differs from the inspected member")
    for path, row in rows.items():
        if observed[path] != (row["bytes"], row["sha256"]):
            refuse(f"extracted artifact bytes disagree with build.json: {path}")
    for directory in (*DIRECTORIES, ""):
        os.chmod(TARGET / directory, 0o555, follow_symlinks=False)

verify_pinned_tree(TARGET, PIN)
print(
    f"verified compatibility website {IDENTITY}: {FILE_COUNT} files, {FILE_BYTES} bytes"
)
