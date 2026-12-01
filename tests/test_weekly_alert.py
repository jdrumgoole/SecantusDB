"""The weekly Tests run's failure is reported (RM-014).

`scripts/weekly_alert.sh` runs against a stand-in `gh` that records its
calls, so no issue is opened; the workflow files are read for the wiring.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKFLOWS = ROOT / ".github" / "workflows"
TITLE = "The weekly Tests run did not pass"

FAKE_GH = r"""#!PYTHON
import json, sys
from pathlib import Path
here = Path(__file__).parent
state = json.loads((here / "gh.json").read_text())
args = sys.argv[1:]
with (here / "calls").open("a") as f:
    f.write(json.dumps(args) + "\n")
if args[1] in state["fail"]:
    sys.exit("gh: HTTP 500")
if args[:2] == ["issue", "list"]:
    print(state["open"])
"""


def _run(
    tmp_path: Path, conclusion: str, open_issue: str = "", fail: tuple[str, ...] = ()
) -> tuple[subprocess.CompletedProcess[str], list[list[str]]]:
    gh = tmp_path / "gh"
    gh.write_text(FAKE_GH.replace("PYTHON", sys.executable))
    gh.chmod(0o755)
    (tmp_path / "gh.json").write_text(json.dumps({"open": open_issue, "fail": list(fail)}))
    done = subprocess.run(
        ["bash", str(ROOT / "scripts/weekly_alert.sh"), conclusion, "https://x/runs/1", "D"],
        capture_output=True,
        text=True,
        env=dict(os.environ, PATH=f"{tmp_path}{os.pathsep}{os.environ['PATH']}"),
        timeout=30,
    )
    calls = tmp_path / "calls"
    lines = calls.read_text().splitlines() if calls.exists() else []
    return done, [json.loads(line) for line in lines]


def test_a_failed_run_opens_an_issue(tmp_path: Path) -> None:
    done, calls = _run(tmp_path, "failure")
    assert done.returncode == 0, done.stderr
    assert [c[1] for c in calls] == ["list", "create"]
    create = calls[1]
    assert create[create.index("--title") + 1] == TITLE
    body = create[create.index("--body") + 1]
    assert "`failure`" in body and "https://x/runs/1" in body


def test_a_cancelled_run_says_it_may_have_checked_nothing(tmp_path: Path) -> None:
    done, calls = _run(tmp_path, "cancelled")
    assert done.returncode == 0, done.stderr
    assert "may have checked nothing" in calls[1][calls[1].index("--body") + 1]


def test_a_second_bad_week_comments_on_the_open_issue(tmp_path: Path) -> None:
    done, calls = _run(tmp_path, "failure", open_issue="42")
    assert done.returncode == 0, done.stderr
    assert [c[1] for c in calls] == ["list", "comment"]
    assert calls[1][2] == "42"


def test_a_passing_run_reports_nothing(tmp_path: Path) -> None:
    done, calls = _run(tmp_path, "success")
    assert done.returncode == 0 and calls == []


def test_an_alert_that_was_not_sent_fails(tmp_path: Path) -> None:
    for step in ("list", "create"):
        where = tmp_path / step
        where.mkdir()
        done, _ = _run(where, "failure", fail=(step,))
        assert done.returncode != 0, step


def test_the_alert_follows_the_workflow_named_tests() -> None:
    """`workflow_run` names its workflow by `name:`, so a rename of Tests
    would stop the alert without an error."""
    assert (WORKFLOWS / "test.yml").read_text().startswith("name: Tests\n")
    alert = (WORKFLOWS / "weekly-alert.yml").read_text()
    assert "workflows: [Tests]" in alert
    assert "github.event.workflow_run.event == 'schedule'" in alert
    assert "github.event.workflow_run.conclusion != 'success'" in alert


def test_a_push_cannot_cancel_the_weekly_run() -> None:
    """GitHub keeps one waiting run in a concurrency group: the scheduled
    run waits in its own."""
    text = (WORKFLOWS / "test.yml").read_text()
    group = next(ln for ln in text.splitlines() if ln.startswith("  group:"))
    assert "github.event_name == 'schedule' && '-schedule'" in group
