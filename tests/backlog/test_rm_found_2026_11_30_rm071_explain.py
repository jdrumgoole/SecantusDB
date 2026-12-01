"""A gap found on 2026-11-30 working RM-071 and since fixed: `explain` of a
bad filter."""

from __future__ import annotations

from typing import Any

import pytest
from pymongo.errors import OperationFailure

FILTERS = [
    {"a": {"$size": -1}},
    {"a": {"$size": 1.5}},
    {"a": {"$size": 2147483648}},
    {"a": {"$type": []}},
]


def _errors(client: Any) -> list[Any]:
    db = client["rm_explain_bad_filter"]
    db.c.drop()
    db.c.insert_one({"a": [1]})
    out: list[Any] = []
    for f in FILTERS:
        for cmd in (
            {"find": "c", "filter": f},
            {"aggregate": "c", "pipeline": [{"$match": f}, {"$count": "n"}], "cursor": {}},
        ):
            try:
                db.command("explain", cmd)
                out.append("ok")
            except OperationFailure as e:
                out.append((e.code, (e.details or {}).get("errmsg")))
    return out


@pytest.mark.backlog_fixed("RM-911")
def test_explain_refuses_a_bad_filter_as_the_command_does(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 refuses each with the error the command itself gives
    (`Failed to parse $size. Expected a non-negative number in: $size: -1`,
    9 `a must match at least one type`). This server answered 2 `unsupported
    or invalid query filter` for the `find`, and a plan for the
    aggregate."""
    assert _errors(rust_mongo) == _errors(mongod)
