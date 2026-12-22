import json, subprocess, sys
from pathlib import Path

TOOL = Path(__file__).parent / "recount-pins"

def _run(tmp_path, counts, pin, *extra):
    (tmp_path / "ci").mkdir(exist_ok=True)
    import shutil; shutil.copy(TOOL, tmp_path / "ci/recount-pins")
    (tmp_path / "ci/recount-pins.json").write_text(json.dumps({"sites": [{"name": "unit", "file": "ci/pins.txt", "pattern": "unit=(?P<count>[0-9]+)"}]}))
    (tmp_path / "ci/pins.txt").write_text(f"unit={pin}\n")
    receipt = tmp_path / "receipt.json"; receipt.write_text(json.dumps({"counts": counts}))
    return subprocess.run([sys.executable, str(tmp_path / "ci/recount-pins"), str(receipt), *extra], capture_output=True, text=True)

def test_count_sites_are_refused_by_name(tmp_path):
    # Exact-count pins are retired: a leftover count site refuses by
    # name (exit 2) on a drop AND on growth, and --apply writes
    # nothing, so the pin stays untouched for a reason that can fail.
    for counts in ({"unit": 5}, {"unit": 12}):
        r = _run(tmp_path, counts, 10, "--apply")
        assert r.returncode == 2
        assert "unit" in r.stderr and "retired count site" in r.stderr
        assert (tmp_path / "ci/pins.txt").read_text() == "unit=10\n"

def test_every_bad_site_is_named(tmp_path):
    # One count site and one misspelled kind: both are named in one
    # refusal, so the first bad entry never hides the second.
    import shutil
    (tmp_path / "ci").mkdir(exist_ok=True)
    shutil.copy(TOOL, tmp_path / "ci/recount-pins")
    (tmp_path / "ci/recount-pins.json").write_text(json.dumps({"sites": [
        {"name": "unit", "file": "ci/pins.txt", "pattern": "unit=(?P<count>[0-9]+)"},
        {"kind": "inventroy", "name": "typo", "file": "ci/inv.txt"},
    ]}))
    (tmp_path / "ci/pins.txt").write_text("unit=10\n")
    receipt = tmp_path / "r.json"; receipt.write_text(json.dumps({"counts": {"unit": 5}}))
    r = subprocess.run([sys.executable, str(tmp_path / "ci/recount-pins"), str(receipt)], capture_output=True, text=True)
    assert r.returncode == 2
    assert "unit" in r.stderr and "retired count site" in r.stderr
    assert "inventroy" in r.stderr and "unknown site kind" in r.stderr

def test_inventory_growth_applies(tmp_path):
    import shutil
    (tmp_path / "ci").mkdir(exist_ok=True)
    shutil.copy(TOOL, tmp_path / "ci/recount-pins")
    (tmp_path / "ci/recount-pins.json").write_text(json.dumps({"sites": [{"kind": "inventory", "name": "s", "file": "ci/inv.txt"}]}))
    (tmp_path / "ci/inv.txt").write_text("a\n")
    receipt = tmp_path / "r.json"; receipt.write_text(json.dumps({"inventories": {"s": ["a", "b"]}}))
    r = subprocess.run([sys.executable, str(tmp_path / "ci/recount-pins"), str(receipt), "--apply"], capture_output=True, text=True)
    assert r.returncode == 0
    assert (tmp_path / "ci/inv.txt").read_text() == "a\nb\n"


def test_inventory_loss_refused(tmp_path):
    import shutil
    (tmp_path / "ci").mkdir(exist_ok=True)
    shutil.copy(TOOL, tmp_path / "ci/recount-pins")
    (tmp_path / "ci/recount-pins.json").write_text(json.dumps({"sites": [{"kind": "inventory", "name": "s", "file": "ci/inv.txt"}]}))
    (tmp_path / "ci/inv.txt").write_text("a\nb\n")
    receipt = tmp_path / "r.json"; receipt.write_text(json.dumps({"inventories": {"s": ["a"]}}))
    r = subprocess.run([sys.executable, str(tmp_path / "ci/recount-pins"), str(receipt)], capture_output=True, text=True)
    assert r.returncode == 1 and "-b" in r.stdout + r.stderr


if __name__ == "__main__":
    from runner_guard import run_main
    sys.exit(run_main(__file__, globals(), "recount-pins"))
