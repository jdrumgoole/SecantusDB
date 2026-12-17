"""RM-017: the spread audit behind ``invoke concurrency-refresh``."""

from __future__ import annotations

import json
from pathlib import Path

from bench.concurrency_audit import audit, main


def _payload(runs: list[list[float]]) -> dict:
    return {
        "meta": {"writers": [1, 8]},
        "servers": {"mongod": {"runs_docs_per_sec": runs}},
    }


def test_clean_cells_pass() -> None:
    assert audit(_payload([[100.0, 150.0, 120.0], [10.0, 24.0, 12.0]])) == []


def test_a_poisoned_run_is_flagged() -> None:
    flagged = audit(_payload([[104000.0, 10500.0, 100000.0], [10.0, 11.0, 12.0]]))
    assert len(flagged) == 1
    assert "mongod @ 1 writers" in flagged[0]


def test_zero_rate_is_flagged() -> None:
    assert audit(_payload([[0.0, 5.0], [10.0, 11.0]]))


def test_committed_results_pass_the_audit() -> None:
    root = Path(__file__).resolve().parent.parent
    assert main(["--results", str(root / "bench/results/concurrency.json")]) == 0


def test_main_fails_on_a_flagged_file(tmp_path: Path) -> None:
    f = tmp_path / "c.json"
    f.write_text(json.dumps(_payload([[100.0, 1000.0], [10.0, 11.0]])))
    assert main(["--results", str(f)]) == 1
