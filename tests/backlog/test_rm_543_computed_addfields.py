"""An `aggregate` whose `$addFields` compute, under `queryFramework: "sbe"`,
explained as mongod 8.2.11 explains it (RM-543): a `project` of mongod's
`$add` / `$multiply` program over the scan's field slots, then
`makeBsonObj`, read from a one-member replica set."""

from __future__ import annotations

import re
from typing import Any

import pytest
from bson import json_util

from tests.backlog.test_rm_found_2026_11_10_rm418 import _explained

_DROPPED = {"serverInfo", "serverParameters", "command", "ok", "$clusterTime", "operationTime"}
_TIMES = {
    "executionTimeMillis",
    "executionTimeMillisEstimate",
    "executionTimeMicros",
    "optimizationTimeMillis",
}


def _normal(value: Any) -> Any:
    if isinstance(value, dict):
        return {k: _normal(v) for k, v in value.items() if k not in _DROPPED | _TIMES}
    if isinstance(value, list):
        return [_normal(v) for v in value]
    if isinstance(value, str):
        return re.sub(
            r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", value
        )
    return value


ADDS = {
    "add_constant": {"s": {"$add": ["$x", 1]}},
    "multiply": {"s": {"$multiply": ["$x", 2]}},
    "add_two_fields": {"s": {"$add": ["$x", "$y"]}},
    "beside_a_constant": {"s": {"$add": ["$x", 1]}, "t": 5},
}


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("name", list(ADDS))
def test_a_computing_add_fields_is_explained_as_mongod_does(
    rust_mongo: Any, mongod_rs_no_yield: Any, name: str, verbosity: str
) -> None:
    cmd = {"aggregate": "a", "pipeline": [{"$addFields": ADDS[name]}], "cursor": {}}
    ours, theirs = (
        json_util.dumps(
            _normal(_explained(c, cmd, {"queryFramework": "sbe"}, verbosity=verbosity)),
            sort_keys=True,
        )
        for c in (rust_mongo, mongod_rs_no_yield)
    )
    assert ours == theirs
