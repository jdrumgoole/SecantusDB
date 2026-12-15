"""`$minMaxScaler`, a window function in mongod 8.2 (RM-10020): what it
answers, what it refuses and the memory its executors report, against a live
mongod.

`memlimit::Layout` names a size per platform, and the removable function's
(`WindowFunctionMinMaxScaler`, one `MinAndMax` past `$min` / `$max`'s) is the
one built from it. CI runs this against Linux mongod 8.2.12, so it is the
check of the Linux sizes (libstdc++), which were measured on macOS only when
the function was written: the figures are compared whole, not as differences
from another function's.
"""

from __future__ import annotations

from typing import Any

import pytest
from bson import Decimal128, Int64

from tests.mongod_live.conftest import mongo_answer, same


def _load(client: Any, docs: list) -> Any:
    client.drop_database("rm10020")
    db = client.rm10020
    if docs:
        db.c.insert_many(docs)
    else:
        db.create_collection("c")
    return db


def _rows(n: int, value: Any = lambda i: i) -> list:
    return [{"_id": i, "n": i, "y": value(i)} for i in range(n)]


def _spec(function: dict, **stage: Any) -> dict:
    return {"$setWindowFields": {"sortBy": {"n": 1}, "output": {"t": function}, **stage}}


def _answer(client: Any, docs: list, function: dict, **stage: Any) -> Any:
    db = _load(client, docs)
    pipeline = [_spec(function, **stage), {"$project": {"_id": 1, "t": 1}}]
    return mongo_answer(lambda: list(db.c.aggregate(pipeline)))


SCALER = {"$minMaxScaler": {"input": "$y"}}
WINDOWS = {
    "default": {},
    "whole": {"window": {"documents": ["unbounded", "unbounded"]}},
    "growing": {"window": {"documents": ["unbounded", "current"]}},
    "ahead": {"window": {"documents": ["unbounded", 3]}},
    "behind": {"window": {"documents": ["current", "unbounded"]}},
    "around": {"window": {"documents": [-1, 1]}},
    "wide": {"window": {"documents": [-5, 5]}},
    "current": {"window": {"documents": [0, 0]}},
    "range growing": {"window": {"range": ["unbounded", "current"]}},
    "range around": {"window": {"range": [-4, 4]}},
    "range behind": {"window": {"range": [0, "unbounded"]}},
}


@pytest.mark.parametrize("name", sorted(WINDOWS))
def test_a_window_is_scaled_by_its_least_and_greatest(
    rust_mongo: Any, mongod: Any, name: str
) -> None:
    docs = _rows(8, lambda i: (i * 5) % 7)
    function = {**SCALER, **WINDOWS[name]}
    want = _answer(mongod, docs, function)
    assert want[0] == "ok" and len(want[1]) == 8, want
    same(_answer(rust_mongo, docs, function), want)


VALUES = {
    "ints": lambda i: i,
    "longs": lambda i: Int64(i * 3),
    "doubles": lambda i: i / 3,
    "decimals": lambda i: Decimal128(str(i)),
    "negative": lambda i: -i * 2,
    "equal": lambda i: 7,
    "nan": lambda i: float("nan") if i == 2 else i,
    "infinity": lambda i: float("inf") if i == 3 else i,
}


@pytest.mark.parametrize("window", ["default", "growing", "around"])
@pytest.mark.parametrize("name", sorted(VALUES))
def test_each_numeric_type_scales_as_mongod_does(
    rust_mongo: Any, mongod: Any, name: str, window: str
) -> None:
    function = {**SCALER, **WINDOWS[window]}
    want = _answer(mongod, _rows(6, VALUES[name]), function)
    assert want[0] == "ok", want
    same(_answer(rust_mongo, _rows(6, VALUES[name]), function), want)


DOMAINS = [
    {"min": 2, "max": 10},
    {"min": -5.5, "max": 10},
    {"min": 0.5, "max": 2.5},
    {"min": {"$add": [1, 1]}, "max": {"$multiply": [5, 2]}},
    {"min": Decimal128("0"), "max": Decimal128("10")},
]


@pytest.mark.parametrize("window", ["default", "growing", "around", "current"])
def test_the_output_domain_is_min_to_max(rust_mongo: Any, mongod: Any, window: str) -> None:
    for domain in DOMAINS:
        function = {"$minMaxScaler": {"input": "$y", **domain}, **WINDOWS[window]}
        want = _answer(mongod, _rows(6), function)
        assert want[0] == "ok", want
        same(_answer(rust_mongo, _rows(6), function), want)


REFUSED = {
    "unknown field": {"$minMaxScaler": {"input": "$y", "hello": 1}},
    "no input": {"$minMaxScaler": {"min": 0, "max": 10}},
    "empty": {"$minMaxScaler": {}},
    "not an object": {"$minMaxScaler": 5},
    "null": {"$minMaxScaler": None},
    "string min": {"$minMaxScaler": {"input": "$y", "min": "a", "max": 10}},
    "bool min": {"$minMaxScaler": {"input": "$y", "min": True, "max": 10}},
    "only min": {"$minMaxScaler": {"input": "$y", "min": 0}},
    "only max": {"$minMaxScaler": {"input": "$y", "max": 10}},
    "equal": {"$minMaxScaler": {"input": "$y", "min": 10, "max": 10}},
    "reversed": {"$minMaxScaler": {"input": "$y", "min": 11, "max": 10}},
    "expression order": {
        "$minMaxScaler": {"input": "$y", "min": {"$multiply": [1, 20]}, "max": {"$divide": [20, 2]}}
    },
    "field min": {"$minMaxScaler": {"input": "$y", "min": "$y", "max": 5}},
    "field max": {"$minMaxScaler": {"input": "$y", "min": 0, "max": {"$add": [1, "$y"]}}},
    "second function": {"$minMaxScaler": {"input": "$y"}, "$sum": "$y"},
    "window not an object": {"$minMaxScaler": {"input": "$y"}, "window": 5},
    "lower past current": {
        "$minMaxScaler": {"input": "$y"},
        "window": {"documents": [1, "unbounded"]},
    },
    "upper before current": {"$minMaxScaler": {"input": "$y"}, "window": {"documents": [-2, -1]}},
    "upper before current, left open": {
        "$minMaxScaler": {"input": "$y"},
        "window": {"documents": ["unbounded", -1]},
    },
    "range lower past current": {
        "$minMaxScaler": {"input": "$y"},
        "window": {"range": [1.5, "unbounded"]},
    },
    "range upper before current": {
        "$minMaxScaler": {"input": "$y"},
        "window": {"range": [-1.5, -0.5]},
    },
    "bound string": {"$minMaxScaler": {"input": "$y"}, "window": {"documents": ["current", "foo"]}},
    "bound fraction": {"$minMaxScaler": {"input": "$y"}, "window": {"documents": [-0.5, 1]}},
    "bounds reversed": {"$minMaxScaler": {"input": "$y"}, "window": {"documents": [2, 1]}},
    "unit on an int sort": {
        "$minMaxScaler": {"input": "$y"},
        "window": {"range": [-1, 1], "unit": "day"},
    },
}


@pytest.mark.parametrize("name", sorted(REFUSED))
def test_what_the_parser_refuses(rust_mongo: Any, mongod: Any, name: str) -> None:
    """Refused whatever the documents: an empty collection answers the same."""
    for docs in ([], _rows(3)):
        want = _answer(mongod, docs, REFUSED[name])
        if docs:
            assert want[0] == "err", want
        same(_answer(rust_mongo, docs, REFUSED[name]), want)


def test_a_double_bound_that_is_whole_is_an_integer(rust_mongo: Any, mongod: Any) -> None:
    for bound in ([-1.0, 1], [0.0, "unbounded"], ["unbounded", {"$add": [0, 1]}]):
        function = {**SCALER, "window": {"documents": bound}}
        want = _answer(mongod, _rows(5), function)
        assert want[0] == "ok", want
        same(_answer(rust_mongo, _rows(5), function), want)


NOT_A_NUMBER = {
    "null": [1, None, 4],
    "missing": [1, "missing", 4],
    "string": [1, "a", 4],
    "bool": [True, 2, 3],
    "far string": [1, 2, 4, "a"],
}


@pytest.mark.parametrize("window", ["default", "growing", "around", "current", "range growing"])
@pytest.mark.parametrize("name", sorted(NOT_A_NUMBER))
def test_a_value_that_is_not_a_number_is_refused_where_it_enters(
    rust_mongo: Any, mongod: Any, name: str, window: str
) -> None:
    def docs() -> list:
        out = []
        for i, v in enumerate(NOT_A_NUMBER[name]):
            row = {"_id": i, "n": i}
            if v != "missing":
                row["y"] = v
            out.append(row)
        return out

    function = {**SCALER, **WINDOWS[window]}
    same(_answer(rust_mongo, docs(), function), _answer(mongod, docs(), function))


def test_a_partition_scales_alone(rust_mongo: Any, mongod: Any) -> None:
    docs = [{"_id": i, "n": i, "p": i % 3, "y": i * i} for i in range(12)]
    for window in ("default", "growing", "around"):
        function = {**SCALER, **WINDOWS[window]}
        want = _answer(mongod, docs, function, partitionBy="$p")
        assert want[0] == "ok", want
        same(_answer(rust_mongo, docs, function, partitionBy="$p"), want)


def _memory(client: Any, docs: list, function: dict, **stage: Any) -> tuple:
    db = _load(client, docs)
    reply = db.command(
        "explain",
        {
            "aggregate": "c",
            "pipeline": [_spec(function, **stage), {"$project": {"_id": 1, "t": 1}}],
            "cursor": {},
        },
        verbosity="executionStats",
    )
    stage = next(s for s in reply["stages"] if "$_internalSetWindowFields" in s)
    return stage["maxFunctionMemoryUsageBytes"]["t"], stage["maxTotalMemoryUsageBytes"]


@pytest.mark.parametrize("n", [1, 2, 5, 25])
def test_the_function_counts_what_its_executor_holds(rust_mongo: Any, mongod: Any, n: int) -> None:
    """A window with no lower end holds two `MinAndMax` (80 bytes) whatever
    its documents; one that drops documents holds `$max`'s function and one
    more `MinAndMax`, and 32 bytes for each value it has taken in (the
    multiset's and the executor's queue's), the one leaving beside the one
    entering. Compared whole against the build's own mongod."""
    for name in sorted(WINDOWS):
        function = {**SCALER, **WINDOWS[name]}
        want = _memory(mongod, _rows(n), function)
        assert _memory(rust_mongo, _rows(n), function) == want, (n, name)


def test_the_function_counts_each_value_by_its_size(rust_mongo: Any, mongod: Any) -> None:
    for name, value in (
        ("doubles", lambda i: float(i)),
        ("longs", lambda i: Int64(i)),
        ("decimals", lambda i: Decimal128(str(i))),
    ):
        function = {**SCALER, "window": {"documents": [-1, 1]}}
        want = _memory(mongod, _rows(6, value), function)
        assert _memory(rust_mongo, _rows(6, value), function) == want, name


def test_a_partition_counts_the_function_once(rust_mongo: Any, mongod: Any) -> None:
    docs = [{"_id": i, "n": i, "p": i % 3, "y": i} for i in range(12)]
    for name in ("default", "around"):
        function = {**SCALER, **WINDOWS[name]}
        want = _memory(mongod, docs, function, partitionBy="$p")
        assert _memory(rust_mongo, docs, function, partitionBy="$p") == want, name
