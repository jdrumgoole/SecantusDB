"""RM-1102's remainder: the planning checks of shapes the enumerator port
does not model, against mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import logged, no_timed_yields
from tests.backlog.test_rm_355_364 import _enumerated_setup, _line


@pytest.mark.backlog("RM-1102")
def test_an_elem_match_through_a_path_index_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line for `{x: {$elemMatch: {e: {$gt: 1}}}, y: 1}`
    over `x.e_1` and `y_1` carries `numInterruptChecks` 8 (measured
    2026-12-10); this server's line prints none."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                _enumerated_setup(["x.e", "y"]),
                lambda d: list(d.c.find({"x": {"$elemMatch": {"e": {"$gt": 1}}}, "y": 1})),
                keep=frozenset({"find"}),
            )
        answers[server] = _line(lines, "find").get("numInterruptChecks")
    assert answers["mongod"] is not None
    assert answers["rust"] == answers["mongod"]
