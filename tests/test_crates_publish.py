"""`scripts/crates_publish.py` skips only versions that are ours."""

from __future__ import annotations

import importlib.util
from pathlib import Path
from typing import Any

import pytest

_SCRIPT = Path(__file__).resolve().parent.parent / "scripts" / "crates_publish.py"


def _module(monkeypatch: pytest.MonkeyPatch, answers: dict[str, Any]) -> Any:
    spec = importlib.util.spec_from_file_location("crates_publish", _SCRIPT)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    monkeypatch.setattr(module, "_crates_io", answers.get)
    return module


def _users(*ids: int) -> dict:
    return {"users": [{"kind": "user", "id": i} for i in ids]}


def test_a_version_of_ours_is_published(monkeypatch: pytest.MonkeyPatch) -> None:
    module = _module(
        monkeypatch,
        {
            "secantus-icu/1.0.0": {"version": {"num": "1.0.0"}},
            "secantus-icu/owners": _users(1, 2),
            "secantus-mdb/owners": _users(2),
        },
    )
    assert module.published("secantus-icu", "1.0.0")
    assert not module.published("secantus-icu", "1.0.1")
    assert not module.published("secantus-new", "1.0.0")


@pytest.mark.parametrize("owners", [_users(9), {}, None])
def test_a_version_of_somebody_elses_stops_the_run(
    monkeypatch: pytest.MonkeyPatch, owners: dict | None
) -> None:
    module = _module(
        monkeypatch,
        {
            "secantus-icu/1.0.0": {"version": {"num": "1.0.0"}},
            "secantus-icu/owners": owners,
            "secantus-mdb/owners": _users(2),
        },
    )
    with pytest.raises(SystemExit, match="no owner of secantus-mdb owns it"):
        module.published("secantus-icu", "1.0.0")
