"""`tools/backlog.py verify` fails a run that did not account for every test.

A test whose process dies leaves no record, and verify looked for failures
among the records only: a regression test a timeout had killed, with its
xdist worker, left it exiting 0 (RM-688's, 2026-12-01).
"""

from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent

TESTS = """
import os
import pytest

@pytest.mark.backlog_fixed("RM-001")
def test_passes():
    pass

@pytest.mark.backlog_fixed("RM-001")
def test_dies():
    if os.environ.get("DIE"):
        os._exit(1)
"""


def _backlog():
    spec = importlib.util.spec_from_file_location("backlog_tool", ROOT / "tools/backlog.py")
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    # Its dataclasses look their module up in sys.modules.
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


def _report(*recs: dict) -> str:
    return "\n".join(json.dumps(r) for r in recs)


def test_a_test_with_no_record_is_incomplete() -> None:
    passed = {"nodeid": "a", "outcome": "passed"}
    read = _backlog().read_report
    assert read(_report({"collected": ["a"]}, passed)) == ({"a": passed}, [])
    assert read(_report({"collected": ["a", "b"]}, passed))[1] == ["never reported: b"]


def test_a_lost_worker_or_no_collection_is_incomplete() -> None:
    passed = {"nodeid": "a", "outcome": "passed"}
    read = _backlog().read_report
    # Every test reported, but a worker died, say in a test's teardown.
    lost = _report({"collected": ["a"]}, passed, {"lost_worker": "gw3: gone"})
    assert read(lost)[1] == ["a worker died: gw3: gone"]
    assert read("")[1] == ["pytest did not finish collecting"]


def test_an_unreadable_record_is_incomplete() -> None:
    passed = {"nodeid": "a", "outcome": "passed"}
    text = _report({"collected": ["a"]}, passed) + '\n{"nodeid": "b", "outco'
    results, problems = _backlog().read_report(text)
    assert results == {"a": passed}
    assert problems == ['an unreadable record: {"nodeid": "b", "outco']


WRITER = """
import sys
import conftest

for i in range(1500):
    conftest._record({"nodeid": f"{sys.argv[1]}-{i}", "pad": "x" * (i % 97)})
"""


def test_records_written_by_several_processes_at_once_all_arrive(tmp_path: Path) -> None:
    """Every xdist worker appends to the one report. On Windows an append is
    a seek and then a write, and four workers lost records to each other
    (one test of 351 on the CI runner, 2026-12-25: verify called the run
    INCOMPLETE, as it should). Run where it matters: Windows."""
    (tmp_path / "conftest.py").write_text((ROOT / "tests/backlog/conftest.py").read_text())
    (tmp_path / "writer.py").write_text(WRITER)
    report = tmp_path / "report.json"
    env = {k: v for k, v in os.environ.items() if not k.startswith(("PYTEST_", "SECANTUS_"))}
    env |= {"SECANTUS_BACKLOG_REPORT": str(report), "PYTHONPATH": str(ROOT)}
    writers = [
        subprocess.Popen([sys.executable, "writer.py", f"w{k}"], cwd=tmp_path, env=env)
        for k in range(4)
    ]
    assert [w.wait(timeout=120) for w in writers] == [0, 0, 0, 0]
    results, problems = _backlog().read_report(report.read_text())
    assert problems == ["pytest did not finish collecting"]
    assert len(results) == 4 * 1500


@pytest.mark.parametrize("workers", ["0", "2"])
@pytest.mark.parametrize("die", [False, True])
def test_a_killed_test_is_seen_in_a_real_run(tmp_path: Path, workers: str, die: bool) -> None:
    """The hooks in tests/backlog/conftest.py, with and without xdist."""
    (tmp_path / "conftest.py").write_text((ROOT / "tests/backlog/conftest.py").read_text())
    (tmp_path / "test_x.py").write_text(TESTS)
    report = tmp_path / "report.json"
    env = {k: v for k, v in os.environ.items() if not k.startswith(("PYTEST_", "SECANTUS_"))}
    env |= {"SECANTUS_BACKLOG_REPORT": str(report), "PYTHONPATH": str(ROOT)}
    if die:
        env["DIE"] = "1"
    out = subprocess.run(
        [
            sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider",
            # In file order: in one process, what follows the killed test never runs.
            "-p", "no:randomly",
            "-c", os.devnull, "--rootdir", str(tmp_path), "-n", workers, str(tmp_path),
        ],
        cwd=tmp_path, env=env, capture_output=True, text=True, timeout=120,
    )  # fmt: skip
    results, problems = _backlog().read_report(report.read_text())
    assert "test_x.py::test_passes" in results, out.stdout + out.stderr
    if not die:
        assert problems == []
    else:
        assert "never reported: test_x.py::test_dies" in problems
        assert any(p.startswith("a worker died: ") for p in problems) == (workers != "0")
