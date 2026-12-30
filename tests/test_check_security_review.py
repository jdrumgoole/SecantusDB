"""`scripts/check_security_review.py` fails a security review that wrote its
report without doing the review."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
from typing import Any

import pytest

ROOT = Path(__file__).resolve().parent.parent
_spec = importlib.util.spec_from_file_location(
    "check_security_review", ROOT / "scripts/check_security_review.py"
)
assert _spec and _spec.loader
check = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(check)


def _log(agents: int, name: str = "Agent", failed: int = 0) -> list[Any]:
    out: list[Any] = [{"type": "system", "subtype": "init"}]
    for i in range(agents):
        call = {"type": "tool_use", "id": f"t{i}", "name": name, "input": {}}
        answer = {"type": "tool_result", "tool_use_id": f"t{i}", "is_error": i < failed}
        out.append({"type": "assistant", "message": {"content": [call]}})
        out.append({"type": "user", "message": {"content": [answer]}})
    return out


@pytest.mark.parametrize("name", ["Agent", "Task"])
def test_agents_that_answered_are_counted(name: str) -> None:
    assert check.agents_run(_log(4, name)) == 4
    assert check.agents_run(_log(4, name, failed=3)) == 1
    assert check.agents_run(_log(4, "Bash")) == 0


def test_a_report_with_no_review_behind_it_fails(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    log = tmp_path / "log.json"
    log.write_text(json.dumps(_log(0)))
    assert check.main(["", str(log), str(tmp_path)]) == 1
    said = capsys.readouterr().out
    assert "0 agents ran" in said
    assert "findings.json was not written" in said
    assert "coverage-ledger.json was not written" in said


def test_an_unreadable_log_fails(tmp_path: Path) -> None:
    assert "the execution log cannot be read: FileNotFoundError" in check.problems(
        tmp_path / "none", tmp_path
    )


def test_the_validators_decide_on_the_records(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    log = tmp_path / "log.json"
    log.write_text(json.dumps(_log(3)))
    for name in check.RECORDS:
        (tmp_path / name).write_text("{}")
    codes = iter([0, 1, 0, 0])

    class Done:
        def __init__(self) -> None:
            self.returncode = next(codes)

    asked = []
    monkeypatch.setattr(check.subprocess, "run", lambda argv, **_: asked.append(argv) or Done())
    assert check.problems(log, tmp_path) == [
        "coverage-ledger.json fails validate-coverage-ledger.cjs"
    ]
    assert all(Path(argv[1]).is_file() for argv in asked)
    (tmp_path / "findings.json").write_text("[]")
    (tmp_path / "coverage-ledger.json").write_text("[]")
    assert check.problems(log, tmp_path) == ["coverage-ledger.json names nothing that was covered"]
    codes = iter([0, 0])
    (tmp_path / "coverage-ledger.json").write_text('[{"id": 1}]')
    assert check.problems(log, tmp_path) == []
