"""Gaps found 2026-11-10 while working RM-418 (query settings' `queryFramework`
choosing the engine), each against a one-member mongod 8.2.11 replica set,
which `setQuerySettings` needs."""

from __future__ import annotations

import re
from typing import Any

import pytest
from bson import Int64

from tests.backlog.conftest import only_on

DB = "rm418found"


def _clear(client: Any) -> None:
    for e in list(client.admin.aggregate([{"$querySettings": {}}])):
        client.admin.command({"removeQuerySettings": e["queryShapeHash"]})


def _explained(
    client: Any,
    cmd: dict,
    settings: dict | None,
    index: bool | list = False,
    verbosity: str = "queryPlanner",
    docs: list | None = None,
) -> dict:
    client.drop_database(DB)
    db = client[DB]
    db.a.insert_many(docs or [{"x": i, "y": i % 2} for i in range(5)])
    if index:
        db.a.create_index("x" if index is True else index)
    _clear(client)
    if settings is not None:
        client.admin.command({"setQuerySettings": dict(cmd, **{"$db": DB}), "settings": settings})
    try:
        return db.command("explain", cmd, verbosity=verbosity)
    finally:
        _clear(client)


def _engine(client: Any, cmd: dict, index: bool | list = False) -> tuple:
    e = _explained(client, cmd, {"queryFramework": "sbe"}, index)
    qp = e["queryPlanner"] if "queryPlanner" in e else e["stages"][0]["$cursor"]["queryPlanner"]
    return e["explainVersion"], sorted(qp["winningPlan"]), qp["queryHash"]


AGG_AND_DISTINCT = [
    {"aggregate": "a", "pipeline": [{"$match": {"x": 1}}], "cursor": {}},
    {"aggregate": "a", "pipeline": [{"$match": {"x": 1}}, {"$addFields": {"z": 1}}], "cursor": {}},
    {"distinct": "a", "key": "y", "query": {"x": 1}},
]


@pytest.mark.backlog_fixed("RM-542")
@pytest.mark.parametrize("cmd", AGG_AND_DISTINCT, ids=["$match", "$match+$addFields", "distinct"])
def test_sbe_framework_pushes_an_aggregate_and_a_distinct(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
) -> None:
    """Under `queryFramework: "sbe"` mongod runs these in SBE; this server
    pushed them as without the setting until RM-542 was fixed."""
    assert _engine(rust_mongo, cmd) == _engine(mongod_rs_no_yield, cmd)


FINDS = [
    (
        {
            "find": "a",
            "filter": {"x": {"$gt": 1}, "y": {"$gt": 0}},
            "projection": {"_id": 0, "x": 1, "y": 1},
        },
        [("x", 1), ("y", 1)],
    ),
    (
        {"find": "a", "filter": {"x": {"$ne": 3}}, "projection": {"_id": 0, "x": 1, "y": 1}},
        [("x", 1), ("y", 1)],
    ),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize("cmd,index", FINDS, ids=["covered compound range", "covered compound $ne"])
def test_sbe_find_shapes_are_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
    index: list,
) -> None:
    """mongod explains these `find`s as the slot-based plans it runs: an
    `ixscan_generic` over the bounds of two fields, covering the projection."""
    assert _engine(rust_mongo, cmd, index) == _engine(mongod_rs_no_yield, cmd, index)


def _find(**fields: Any) -> dict:
    return {"find": "a", **fields}


_XY = [("x", 1), ("y", 1)]
_XYZ = [("x", 1), ("y", 1), ("z", 1)]
_COVERED = {"_id": 0, "x": 1, "y": 1}
COVERED_SORTS = [
    (_find(filter={"x": {"$gt": 1}}, projection=_COVERED, sort={"y": 1}), _XY),
    (_find(filter={"x": {"$gt": 1}}, projection=_COVERED, sort={"y": -1}), _XY),
    (_find(filter={"x": {"$gt": 1}}, projection=_COVERED, sort={"y": -1}, skip=1), _XY),
    (_find(filter={"x": 1}, projection=_COVERED, sort={"y": 1}), _XY),
    (_find(filter={"x": {"$ne": 3}}, projection=_COVERED, sort={"y": 1}), _XY),
    (
        _find(filter={"x": {"$gt": 1}, "y": {"$mod": [2, 0]}}, projection=_COVERED, sort={"y": 1}),
        _XY,
    ),
    (
        _find(
            filter={"x": {"$gt": 1}},
            projection={"_id": 0, "x": 1, "y": 1, "z": 1},
            sort={"y": 1, "z": -1},
        ),
        _XYZ,
    ),
    (
        _find(
            filter={"x": {"$gt": 1}},
            projection={"_id": 0, "x": 1, "y": 1, "z": 1},
            sort={"x": 1, "y": 1, "z": -1},
        ),
        _XYZ,
    ),
    # With a limit, or a key the projection drops, the projection is over
    # the sort (`buildSortCovered`).
    (_find(filter={"x": {"$gt": 1}}, projection=_COVERED, sort={"y": 1}, limit=2), _XY),
    (_find(filter={"x": {"$gt": 1}}, projection=_COVERED, sort={"y": -1}, limit=3), _XY),
    (_find(filter={"x": {"$gt": 1}}, projection={"_id": 0, "x": 1}, sort={"y": 1}), _XY),
    (_find(filter={"x": {"$gt": 1}}, projection={"_id": 0, "x": 1}, sort={"y": 1}, skip=2), _XY),
    (_find(filter={"x": {"$gt": 1}}, projection={"_id": 0, "x": 1}, sort={"y": 1}, limit=3), _XYZ),
    (
        _find(filter={"x": {"$gt": 1}}, projection={"_id": 0, "x": 1, "z": 1}, sort={"y": 1}),
        _XYZ,
    ),
    (
        _find(filter={"x": {"$gt": 1}}, projection={"_id": 0, "x": 1}, sort={"y": 1, "z": -1}),
        _XYZ,
    ),
    (
        _find(
            filter={"x": {"$gt": 1}},
            projection={"_id": 0, "x": 1, "y": 1, "z": 1},
            sort={"y": 1, "z": -1},
            limit=3,
        ),
        _XYZ,
    ),
    (_find(filter={"x": {"$ne": 3}}, projection=_COVERED, sort={"y": 1}, limit=2), _XY),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd,index",
    COVERED_SORTS,
    ids=lambda c: str({k: v for k, v in c.items() if k != "find"}) if isinstance(c, dict) else "",
)
def test_sbe_sort_over_a_covered_projection_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
    index: list,
) -> None:
    """mongod runs a blocking sort over a covered projection in SBE: the
    projection under the `SORT` when it keeps the keys and there is no
    limit (`getSortKeyAsc` of the key fields' slots, the object carried),
    over it otherwise (`buildSortCovered`: each key's slot `?: null`, every
    slot the scan read carried). The plan and its run are mongod's."""
    assert _built(rust_mongo, cmd, index) == _built(mongod_rs_no_yield, cmd, index)


_XYZ_COVERED = {"_id": 0, "x": 1, "y": 1, "z": 1}
MERGED_SORTS = [
    (_find(filter={"x": {"$in": [1, 2]}}, projection=_COVERED, sort={"y": 1}), _XY),
    (_find(filter={"x": {"$in": [1, 2, 3]}}, projection={"_id": 0, "x": 1}, sort={"y": 1}), _XY),
    (_find(filter={"x": {"$in": [1, 2]}}, projection={"_id": 0, "y": 1}, sort={"y": -1}), _XY),
    (_find(filter={"x": {"$in": [1, 2]}}, projection=_COVERED, sort={"y": 1}, limit=1), _XY),
    (_find(filter={"x": {"$in": [1, 2]}}, projection=_COVERED, sort={"y": 1}, skip=1), _XY),
    (
        _find(filter={"x": {"$in": [1, 2]}}, projection=_COVERED, sort={"y": 1}, skip=1, limit=2),
        _XY,
    ),
    (
        _find(filter={"x": {"$in": [1, 2, 3, 4]}}, projection=_COVERED, sort={"y": -1}, limit=3),
        _XY,
    ),
    (_find(filter={"x": {"$in": [2, 1, 2]}}, projection=_COVERED, sort={"y": 1}), _XY),
    (_find(filter={"x": {"$in": [1, 2]}}, projection=_XYZ_COVERED, sort={"y": 1}), _XYZ),
    (_find(filter={"x": {"$in": [1, 2]}}, projection={"_id": 0, "z": 1}, sort={"y": -1}), _XYZ),
    (
        _find(filter={"x": {"$in": [1, 2]}}, projection=_COVERED, sort={"y": 1}),
        [("x", -1), ("y", -1)],
    ),
    (
        _find(filter={"x": {"$in": [1, 2]}}, projection=_COVERED, sort={"y": -1}),
        [("x", -1), ("y", -1)],
    ),
    (
        _find(
            filter={"x": {"$in": [1, 2]}}, projection=_COVERED, sort={"y": 1}, hint={"x": 1, "y": 1}
        ),
        _XY,
    ),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd,index",
    MERGED_SORTS,
    ids=lambda c: str({k: v for k, v in c.items() if k != "find"}) if isinstance(c, dict) else "",
)
def test_sbe_sort_over_a_covered_projection_of_several_points_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
    index: list,
) -> None:
    """The points of an `$in` under a blocking sort that a projection sits
    on are read by mongod 8.2.11 as an `smerge` of an `ixseek` per point
    (`[4] project` over `[3] smerge`, the sort the index gives), explained
    as SBE: each scan reads the kept fields' keys and the sort's, the merge
    hands over their values and the sort key, and the projection is a
    `PROJECTION_DEFAULT` of `makeBsonObj`, under its skip and limit. The
    plan and its run (the scans pulled once each, and again for each row
    they supply) are mongod's. Fixed 2026-12-14."""
    assert _built(rust_mongo, cmd, index) == _built(mongod_rs_no_yield, cmd, index)


BUILT_FINDS = [
    _find(filter={"x": {"$in": [1, 2]}}),
    _find(filter={"x": {"$in": [2, 1, 1]}}),
    _find(filter={"x": {"$in": [2.0, 1.5, Int64(3), -0.0, 1e20, "a b", True]}}),
    _find(filter={"x": {"$in": [1, 2]}, "y": {"$gt": 0}}),
    _find(filter={"x": {"$in": [1, 2]}, "y": {"$in": [3, 4]}}),
    _find(filter={"d.e": {"$in": [1, 2]}}),
    _find(filter={"x": {"$in": [1, 2]}}, skip=1, limit=2),
    _find(filter={"x": 1}, projection={"y": 1}),
    _find(filter={"x": 1}, projection={"_id": 0, "y": 1}),
    _find(filter={"x": 1}, projection={"_id": 0, "x": 1}),
    _find(filter={"x": 1}, projection={"_id": 1, "z": 1, "y": 1}),
    _find(filter={"x": 1}, projection={"_id": 0, "z": 1, "y": 1}),
    _find(filter={"x": 1}, projection={"z": 0, "y": 0}),
    _find(filter={"x": 1}, projection={"_id": 0}),
    _find(filter={"x": 1}, projection={"_id": 1}),
    _find(filter={}, projection={"y": 1}),
    _find(filter={"x": 1}, projection={"y": 1}, limit=2),
    _find(filter={"x": 1}, projection={"y": 1}, skip=1),
    _find(filter={"x": {"$in": [1, 2]}}, projection={"y": 1}),
    _find(filter={"x": 1}, projection={"y": 1}, skip=1, limit=2),
    _find(filter={}, projection={"_id": 0, "x": 1}, skip=2, limit=1),
    _find(filter={}, projection={"d.e": 1}),
    _find(filter={"x": 1}, projection={"_id": 0, "d.e": 1, "y": 1}),
    _find(filter={}, projection={"d.e": 0}),
    _find(filter={}, projection={"_id": 0, "d.e": 1}),
    _find(filter={}, projection={"d.e": 1, "d.f": 1}),
    _find(filter={}, projection={"d.e": 1, "y": 1, "d.f": 1}),
    _find(filter={}, projection={"d.e.f": 1}),
    _find(filter={}, projection={"d.e": 0, "y": 0}),
    _find(filter={}, projection={"_id": 0, "d.e": 0}),
    _find(filter={}, projection={"d.e": 1}, skip=1, limit=2),
    _find(filter={}, projection={"_id.a": 1}),
    _find(filter={}, projection={"z": {"$multiply": ["$x", 2]}}),
    _find(filter={}, projection={"_id": 0, "z": {"$multiply": ["$x", "$y", 3]}}),
    _find(filter={}, projection={"z": {"$multiply": [2, "$x", 1.5]}, "y": 1}),
]


def _built(client: Any, cmd: dict, index: bool | list = False, docs: list | None = None) -> tuple:
    """The plan and its run, the collection's UUID taken out."""
    e = _explained(
        client, cmd, {"queryFramework": "sbe"}, index, verbosity="executionStats", docs=docs
    )
    wp = e["queryPlanner"]["winningPlan"]
    sbp = {k: re.sub(r'@"[0-9a-f-]{36}"', '@"uuid"', v) for k, v in wp["slotBasedPlan"].items()}
    stats = e["executionStats"]
    for k in ("executionTimeMillis",):
        stats.pop(k, None)
    return e["explainVersion"], wp["queryPlan"], sbp, _untimed(stats)


def _untimed(d: Any) -> Any:
    if isinstance(d, dict):
        return {k: _untimed(v) for k, v in d.items() if k != "executionTimeMillisEstimate"}
    return d


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd", BUILT_FINDS, ids=lambda c: str({k: v for k, v in c.items() if k != "find"})
)
def test_sbe_find_in_and_projection_are_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
) -> None:
    """An `$in` and a simple projection under `queryFramework: "sbe"` were
    explained in the classic shape; they now print and run as mongod's
    slot programs (`isMember` over an `InList`, `makeBsonObj`, `newBsonObj`),
    a `$multiply` projection included."""
    assert _built(rust_mongo, cmd) == _built(mongod_rs_no_yield, cmd)


def _add(*args: Any) -> dict:
    return {"$add": list(args)}


COMPUTED_FINDS = [
    _find(filter={}, projection={"z": _add("$x", 1)}),
    _find(filter={}, projection={"z": _add(1, "$x", 2)}),
    _find(filter={}, projection={"z": _add("$x", 1, "$y")}),
    _find(filter={}, projection={"z": _add("$x", 1, 2, 3)}),
    _find(filter={}, projection={"z": _add("$x")}),
    _find(filter={}, projection={"z": _add("$x", "$x")}),
    _find(filter={}, projection={"z": _add("$b", "$a")}),
    _find(filter={}, projection={"z": _add("$x", "$y", "$w")}),
    _find(filter={}, projection={"z": _add("$x", "$y", "$w", "$v")}),
    _find(filter={}, projection={"z": _add("$x", "$y", "$w", "$v", "$u")}),
    _find(filter={}, projection={"z": _add("$x", "$y", "$w", "$v", "$u", "$t", "$s")}),
    _find(filter={}, projection={"z": _add("$x", 1.5)}),
    _find(filter={}, projection={"z": _add("$x", Int64(5))}),
    _find(filter={}, projection={"_id": 1, "z": _add("$x", 1)}),
    _find(filter={}, projection={"z": _add("$x", 1), "_id": 1}),
    _find(filter={}, projection={"z": _add("$x", 1), "_id": 0}),
    _find(filter={}, projection={"x": _add("$x", 1)}),
    _find(filter={}, projection={"z": _add("$x", 1), "w": _add("$y", 2)}),
    _find(filter={}, projection={"Z": _add("$X", "$x")}),
    _find(filter={}, projection={"z": "$x"}),
    _find(filter={}, projection={"_id": 0, "z": "$x"}),
    _find(filter={"x": 1}, projection={"y": "$x"}),
    _find(filter={}, projection={"b": "$a", "a": "$b"}),
    _find(filter={}, projection={"z": "$x", "w": _add("$x", 1)}),
    _find(filter={}, projection={"z": {"$literal": 1}, "w": {"$literal": "a"}}),
    _find(filter={}, projection={"z": {"$literal": 1}, "w": _add("$x", 1)}),
    _find(filter={}, projection={"z": {"$literal": None}, "w": {"$literal": 1.5}}),
    _find(filter={}, projection={"z": {"$literal": Int64(5)}, "w": {"$literal": True}}),
    _find(filter={}, projection={"_id": 0, "z": {"$literal": 1}}),
    _find(filter={}, projection={"z": "s"}),
    _find(filter={"x": {"$gt": 1}}, projection={"z": _add("$x", 1)}),
    _find(filter={"y": 1}, projection={"z": _add("$x", 1)}),
    _find(filter={"k": 1}, projection={"z": _add("$m", "$a")}),
    _find(filter={"d.e": 1}, projection={"z": _add("$x", 1)}),
    _find(filter={"x": {"$in": [1, 2]}}, projection={"z": _add("$x", 1)}),
    _find(filter={}, projection={"z": _add("$x", 1)}, limit=2),
    _find(filter={}, projection={"z": _add("$x", 1)}, skip=1),
    _find(filter={"y": 1}, projection={"z": _add("$x", 1)}, skip=1, limit=2),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd", COMPUTED_FINDS, ids=lambda c: str({k: v for k, v in c.items() if k != "find"})
)
def test_sbe_computed_projection_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
) -> None:
    """A projection whose fields are all computed, under `queryFramework:
    "sbe"`, was explained in the classic shape; one of top-level fields,
    constants and `$add`s of fields and numbers now prints and runs as
    mongod's `newBsonObj` over a `project` of the computed values."""
    assert _built(rust_mongo, cmd) == _built(mongod_rs_no_yield, cmd)


KEPT_AND_COMPUTED = [
    {"y": 1, "z": _add("$x", 1)},
    {"z": _add("$x", 1), "y": 1},
    {"_id": 0, "y": 1, "z": _add("$x", 1)},
    {"_id": 1, "y": 1, "z": _add("$x", 1)},
    {"y": 1, "_id": 1, "z": _add("$x", 1)},
    {"y": 1, "z": _add("$x", 1), "_id": 1},
    {"y": 1, "z": "$x"},
    {"z": "$x", "y": 1},
    {"y": 1, "z": {"$literal": 1}},
    {"_id": 0, "z": {"$literal": 1}, "y": 1},
    {"y": 1, "z": _add("$x", 1), "w": _add("$y", 2)},
    {"z": _add("$x", 1), "y": 1, "w": _add("$y", 2)},
    {"w": 1, "z": "$x", "v": {"$literal": 2}, "y": 1, "u": _add("$x", 1)},
    {"y": 1, "z": "$x", "w": "$y"},
    {"y": 1, "z": "$y"},
    {"b": 1, "a": "$b", "c": "$a"},
    {"z": "$_id", "y": 1},
    {"_id": 0, "z": "$_id", "y": 1},
    {"x": _add("$x", 1), "y": 1},
    {"y": 1, "z": _add("$x", "$w", "$v")},
    {"d.e": 1, "z": "$x"},
    {"z": "$x", "d.e": 1, "y": 1},
    {"d.e": 1, "z": _add("$x", 1)},
    {"y": True, "z": "s"},
    {"_id": 0, "y": 1, "w": 1, "z": "$x"},
    {"_id": 0, "w": 1, "z": "$x", "y": 1},
    {"_id": 0, "y": 1, "z": "$y"},
    {"_id": 0, "y": 1, "z": "$x", "w": "$v"},
    {"z": "$x", "_id": 0, "y": 1},
    {"z": "$x", "_id": 1, "y": 1},
    {"y": 1, "z": "$x", "_id": 0},
    {"_id": 0, "d.e": 1, "z": "$x"},
    {"_id": 0, "z": "$x", "d.e": 1},
    {"_id": 0, "d.e": 1, "z": {"$literal": 1}},
    {"_id": 0, "d.e": 1, "z": "$x", "w": {"$literal": 1}},
    {"_id": 0, "d.e": 1, "d.f": 1, "z": "$x"},
    {"_id": 0, "d.e": 1, "y": 1, "z": "$x"},
    {"_id": 0, "d.e.f": 1, "z": "$x"},
    {"_id": 0, "d.e": 1, "z": "$d"},
    {"_id.a": 1, "z": "$x"},
    {"_id.a": 1, "y": 1, "z": "$x"},
    {"_id": 0, "y": 1, "b": 1, "c": 1, "z": "$x", "w": "$y", "v": {"$literal": 1}},
    {"y": 1.0, "z": "$x"},
    {"_id": 0, "a": {"$literal": 1}, "y": 1, "b": {"$literal": 2}},
    {"d.e": 1, "z": "$x", "d.f": 1},
    {"z": "$x"},
    {"_id": 1, "z": "$x"},
]
_KEPT = {"y": 1, "z": _add("$x", 1)}
_ONE_KEPT = {"_id": 0, "y": 1, "z": "$x"}
KEPT_AND_COMPUTED_FINDS = [
    *(_find(filter={}, projection=p) for p in KEPT_AND_COMPUTED),
    _find(filter={"x": {"$gt": 1}}, projection=_KEPT),
    _find(filter={"y": 1}, projection=_KEPT),
    _find(filter={"k": 1}, projection=_KEPT),
    _find(filter={"x": {"$in": [1, 2]}}, projection=_KEPT),
    _find(filter={}, projection=_KEPT, limit=2),
    _find(filter={}, projection=_KEPT, skip=1),
    _find(filter={"y": 1}, projection=_KEPT, skip=1, limit=2),
    _find(filter={"y": 1}, projection=_ONE_KEPT, skip=1),
    _find(filter={"k": 1}, projection={"_id": 0, "y": 1, "z": {"$literal": 1}}, limit=2),
    _find(filter={"y": 1, "x": {"$gt": 0}}, projection=_ONE_KEPT, skip=1, limit=2),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd",
    KEPT_AND_COMPUTED_FINDS,
    ids=lambda c: str({k: v for k, v in c.items() if k != "find"}),
)
def test_sbe_computed_beside_kept_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
) -> None:
    """A computed field beside a kept one, under `queryFramework: "sbe"`,
    was explained in the classic shape; it now prints and runs as mongod's
    `makeBsonObj` with an `Add` per computed field, or as a `newBsonObj`
    when one field is kept."""
    assert _built(rust_mongo, cmd) == _built(mongod_rs_no_yield, cmd)


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize("keep_id", [True, False])
def test_sbe_computed_projection_of_the_id_plans_as_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    keep_id: bool,
) -> None:
    """A computed field that reads `_id` plans as mongod's. The plan alone
    is compared: its `_id`s are ObjectIds, so the `$add` fails as it runs
    (`test_explain_reports_a_projection_that_fails`)."""
    cmd = _find(filter={}, projection={"_id": keep_id, "z": _add("$_id", 1)})
    assert _built(rust_mongo, cmd)[:3] == _built(mongod_rs_no_yield, cmd)[:3]


def _failed_run(client: Any, settings: dict | None) -> tuple:
    cmd = _find(filter={}, projection={"z": {"$add": ["$_id", 1]}})
    stats = _explained(client, cmd, settings, verbosity="executionStats")["executionStats"]
    return tuple(
        stats.get(k)
        for k in ("executionSuccess", "errorCode", "errorMessage", "nReturned", "totalDocsExamined")
    )


@pytest.mark.backlog_fixed("RM-898")
@pytest.mark.parametrize("settings", [None, {"queryFramework": "sbe"}], ids=["classic", "sbe"])
def test_explain_reports_a_projection_that_fails(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    settings: dict | None,
) -> None:
    """mongod 8.2.11 explains a run whose projection fails as
    `executionSuccess: false` with its error, stopped at the document that
    failed, in both engines; this server answered `executionSuccess: true`
    and ran the plan over every document."""
    assert _failed_run(rust_mongo, settings) == _failed_run(mongod_rs_no_yield, settings)


def _untimed(d: Any) -> Any:
    if isinstance(d, dict):
        return {
            k: _untimed(v)
            for k, v in d.items()
            if k not in ("executionTimeMillis", "executionTimeMillisEstimate")
        }
    if isinstance(d, list):
        return [_untimed(v) for v in d]
    return d


def _failed_stats(client: Any, cmd: dict, settings: dict | None) -> dict:
    client.drop_database(DB)
    db = client[DB]
    db.b.insert_many(
        [{"_id": 1, "x": 1}, {"_id": 2, "x": "s"}, {"_id": 3, "x": 3}, {"_id": 4, "x": 4}]
    )
    _clear(client)
    if settings is not None:
        client.admin.command({"setQuerySettings": dict(cmd, **{"$db": DB}), "settings": settings})
    try:
        return _untimed(db.command("explain", cmd, verbosity="executionStats")["executionStats"])
    finally:
        _clear(client)


_ADD_X = {"z": {"$add": ["$x", 1]}}
FAILING_FINDS = [
    {"find": "b", "filter": {}, "projection": _ADD_X},
    {"find": "b", "filter": {"_id": {"$gte": 1}}, "projection": _ADD_X},
    {"find": "b", "filter": {}, "projection": _ADD_X, "limit": 3},
    {"find": "b", "filter": {}, "projection": _ADD_X, "skip": 1},
    {"find": "b", "filter": {}, "projection": _ADD_X, "sort": {"_id": -1}},
    {"find": "b", "filter": {}, "projection": _ADD_X, "limit": 1},
]


@pytest.mark.backlog_fixed("RM-898")
@pytest.mark.parametrize("settings", [None, {"queryFramework": "sbe"}], ids=["classic", "sbe"])
@pytest.mark.parametrize(
    "cmd", FAILING_FINDS, ids=lambda c: str({k: v for k, v in c.items() if k != "find"})
)
def test_explain_of_a_failing_projection_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    settings: dict | None,
    cmd: dict,
) -> None:
    """The whole `executionStats` of a run whose projection fails on its
    second document (or not at all, under a limit of one) is mongod
    8.2.11's: the counts up to that document, `failed: true` on the stage
    that failed and each over it (classic), `closes: 0` on every stage and
    an `nlj`'s inner side (SBE)."""
    assert _failed_stats(rust_mongo, cmd, settings) == _failed_stats(
        mongod_rs_no_yield, cmd, settings
    )


SORTED_FINDS = [
    _find(filter={}, sort={"d.e": 1}),
    _find(filter={}, sort={"d.e": -1}),
    _find(filter={}, sort={"d.e": 1}, limit=2),
    _find(filter={}, sort={"d.e": 1}, skip=1),
    _find(filter={}, sort={"d.e": 1}, skip=1, limit=2),
    _find(filter={"x": {"$gt": 1}}, sort={"d.e": 1}),
    _find(filter={"y": {"$in": [1, 2]}, "x": {"$gt": 1}}, sort={"d.e": 1}),
    _find(filter={"x": {"$gt": 1}, "y": {"$lt": 3}}, sort={"d.e": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"d.e": 1}, skip=1, limit=2),
    _find(filter={}, sort={"d.e.f": 1}),
    _find(filter={}, sort={"d.e.f.g": -1}),
    _find(filter={}, sort={"d.e.f": -1}, skip=1, limit=2),
    _find(filter={}, sort={"d.e": 1, "x": 1}),
    _find(filter={}, sort={"x": 1, "d.e": 1}),
    _find(filter={}, sort={"d.e": 1, "x": 1, "y": 1}),
    _find(filter={}, sort={"d.e": 1, "f.g": 1}),
    _find(filter={}, sort={"d.e": 1, "f.g": 1, "h.i": -1}),
    _find(filter={}, sort={"x": 1, "d.e": 1, "f.g": 1}),
    _find(filter={"x": 1}, sort={"d.e": 1, "y": -1}, limit=3),
    _find(filter={}, sort={"d.e": 1}, projection={"y": 1}),
    _find(filter={}, sort={"d.e": 1}, projection={"d": 1}),
    _find(filter={}, sort={"d.e": 1}, projection={"y": 1}, skip=1, limit=2),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": -1}),
    _find(filter={"x": {"$gt": 1}}, sort={"x": 1}),
    _find(filter={}, sort={"y": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, limit=2),
    _find(filter={"x": {"$in": [1, 3]}}, sort={"y": -1}, limit=1),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1, "x": -1}),
    _find(filter={}, sort={"y": -1, "x": 1}, limit=2),
    _find(filter={"x": {"$gt": 1}}, sort={"z": 1, "y": -1}),
    _find(filter={"x": 1}, sort={"z": 1, "y": 1, "b": -1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, skip=1),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, skip=1, limit=2),
    _find(filter={}, sort={"y": -1, "x": 1}, skip=2, limit=1),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"y": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"_id": 0, "y": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"z": 0}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"y": 0}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"_id": 0, "x": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"_id": 0, "z": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"y": 1}, limit=2),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"y": 1}, skip=1),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"_id": 0, "x": 1}, skip=1),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"y": 0}, skip=1),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1, "x": -1}, projection={"y": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1, "x": -1}, projection={"x": 1, "y": 1}),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"y": 1}, skip=1, limit=2),
    _find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"d.e": 1}),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd", SORTED_FINDS, ids=lambda c: str({k: v for k, v in c.items() if k != "find"})
)
def test_sbe_sorted_find_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
) -> None:
    """A `find` sorted on top-level fields under `queryFramework: "sbe"`
    was explained in the classic shape; it now prints and runs as mongod's
    `sort` over a `project` of `getSortKeyAsc` / `getSortKeyDesc`, with the
    parallel-arrays check for two keys or more, a skip a `limitskip`
    over the sort, and a skip with a limit the sort's top-k as a `let` of
    their sum. A simple projection goes under the sort when the sort has
    no limit and the projection keeps its keys, over it otherwise. A key
    on a path was explained classic until 2026-11-29; it is now mongod's
    `traverseP` of each level, with `getNonLeafSortKeyAsc` /
    `getNonLeafSortKeyDesc` over an array."""
    if cmd.get("skip") and cmd.get("limit"):
        only_on(
            "x86_64",
            why="mongod numbers the skip's slot before the limit's on x86_64 (Linux 8.2.12), "
            "the limit's first on arm64 (Linux and macOS 8.2.11); Linux x86_64 is the exemplar",
        )
    assert _built(rust_mongo, cmd) == _built(mongod_rs_no_yield, cmd)


INDEXED_FINDS = [
    _find(filter={"x": 1}),
    _find(filter={"x": {"$in": [1, 3]}}),
    _find(filter={"x": 1, "y": 1}),
    _find(filter={"x": {"$gte": 1, "$lt": 3}}),
    _find(filter={"x": {"$in": [1, 3]}, "y": 0}),
    _find(filter={"x": {"$gte": 1}}, limit=2),
    _find(filter={"x": {"$gte": 1}}, skip=1),
    _find(filter={"x": {"$gte": 1}}, skip=1, limit=2),
    _find(filter={"x": {"$gte": 1}, "y": 1}, skip=1),
    _find(filter={"x": {"$gte": 1}, "y": 1}, limit=2),
    _find(filter={"x": {"$gte": 1}, "y": 1}, skip=1, limit=2),
    _find(filter={"x": {"$in": [1, 3]}}, limit=1),
    _find(filter={"x": {"$in": [1, 3]}}, skip=1),
    _find(filter={"x": {"$in": [1, 3]}}, skip=1, limit=1),
    # What the index left keeps its order in the filter.
    _find(filter={"x": {"$gte": 1}, "y": {"$gte": 0}, "z": None}),
    # A limit met at the index's last entry.
    _find(filter={"x": {"$gte": 0, "$lte": 3}, "y": 1}, limit=2),
    _find(filter={"x": 1}, projection={"y": 1}),
    _find(filter={"x": 1}, projection={"_id": 0, "y": 1}),
    _find(filter={"x": 1}, projection={"y": 0}),
    _find(filter={"x": 1}, projection={"_id": 0, "d.e": 1}),
    _find(filter={"x": 1}, projection={"y": 1, "z": "$x"}),
    _find(filter={"x": 1}, projection={"z": {"$add": ["$y", 1]}}),
    _find(filter={"x": {"$gte": 1}}, projection={"_id": 0, "y": 1}, skip=1, limit=2),
    _find(filter={"x": {"$gte": 1}, "y": 1}, projection={"y": 1}, skip=1, limit=2),
    _find(filter={"x": {"$in": [1, 3]}, "y": 0}, projection={"_id": 0, "y": 1}),
    _find(filter={"x": {"$gte": 1}}, sort={"y": 1}),
    _find(filter={"x": {"$gte": 1}}, sort={"d.e": 1}),
    _find(filter={"x": {"$gte": 1}, "y": 1}, sort={"y": -1, "z": 1}),
    _find(filter={"x": {"$in": [1, 3]}}, sort={"y": 1}, limit=2),
    _find(filter={"x": {"$gte": 1}}, sort={"y": 1}, skip=1),
    _find(filter={"x": {"$gte": 1}}, sort={"y": 1}, skip=1, limit=2),
    _find(filter={"x": {"$gte": 1}}, sort={"y": 1}, projection={"y": 1}),
    _find(filter={"x": {"$gte": 1}}, sort={"y": 1}, projection={"_id": 0, "z": 1}, limit=2),
    _find(filter={"x": {"$gte": 1}}, sort={"x": 1}),
    _find(filter={"x": {"$gte": 1}, "y": 1}, sort={"x": -1}, limit=2),
    _find(filter={"x": {"$in": [1, 3]}}, sort={"x": -1}, projection={"y": 1}, skip=1),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd", INDEXED_FINDS, ids=lambda c: str({k: v for k, v in c.items() if k != "find"})
)
def test_sbe_indexed_find_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
) -> None:
    """An index-served `find` under `queryFramework: "sbe"` was explained
    in the classic shape; it now prints and runs as mongod's `nlj` of an
    `ixseek` and a `limit 1` `seek` of each document, under a `filter` of
    what the index left of the query, and under its skip and limit (a skip
    with no filter over it planned over the `ixseek`). One with a
    projection or a sort was explained classic until 2026-11-30; the
    `seek` now reads the fields those need, and a sort the index gives
    builds no `sort`. Until then too the filter was printed in another
    order than mongod's, and a limit met at the last entry said the
    `ixseek` was at its end."""
    if cmd.get("sort") == {"y": 1} and cmd.get("skip") and cmd.get("limit"):
        only_on(
            "x86_64",
            why="mongod numbers the skip's slot before the limit's on x86_64 (Linux 8.2.12), "
            "the limit's first on arm64 (Linux and macOS 8.2.11); Linux x86_64 is the exemplar",
        )
    assert _built(rust_mongo, cmd, True) == _built(mongod_rs_no_yield, cmd, True)


COVERED = {"_id": 0, "x": 1}

COVERED_FINDS = [
    ([("x", 1)], _find(filter={"x": 1}, projection=COVERED)),
    ([("x", 1)], _find(filter={"x": {"$gte": 1}}, projection=COVERED, limit=2)),
    ([("x", 1)], _find(filter={"x": {"$gte": 1}}, projection=COVERED, skip=1)),
    ([("x", 1)], _find(filter={"x": {"$gte": 1}}, projection=COVERED, skip=1, limit=2)),
    ([("x", 1)], _find(filter={"x": {"$in": [1, 3]}}, projection=COVERED)),
    ([("x", 1)], _find(filter={"x": {"$in": [1, 3]}}, projection=COVERED, limit=1)),
    ([("x", 1)], _find(filter={"x": {"$in": [1, 3]}}, projection=COVERED, skip=1)),
    ([("x", 1)], _find(filter={"x": {"$in": [1, 3]}}, projection=COVERED, skip=1, limit=1)),
    ([("x", 1)], _find(filter={"x": {"$gte": 1}}, projection=COVERED, sort={"x": -1})),
    ([("x", 1)], _find(filter={}, projection=COVERED, sort={"x": 1})),
    ([("x", -1)], _find(filter={"x": {"$gte": 1}}, projection=COVERED)),
    # The key's order, whatever the projection's.
    ([("x", 1), ("y", 1)], _find(filter={"x": 1}, projection={"_id": 0, "y": 1, "x": 1})),
    ([("x", 1), ("y", 1)], _find(filter={"x": {"$gte": 1}}, projection={"_id": 0, "y": 1})),
    ([("x", 1), ("y", 1)], _find(filter={"x": 1, "y": 1}, projection={"y": 1, "_id": 0})),
    (
        [("x", 1), ("y", 1)],
        _find(filter={"x": {"$in": [1, 3]}}, projection={"_id": 0, "y": 1, "x": 1}),
    ),
    # A key field no document has, and one left out between two.
    (
        [("x", 1), ("y", -1), ("z", 1)],
        _find(filter={"x": {"$gte": 1}}, projection={"_id": 0, "z": 1, "x": 1}),
    ),
    (
        [("x", -1), ("y", 1)],
        _find(filter={"x": {"$gte": 1}}, sort={"x": 1}, projection={"_id": 0, "x": 1, "y": 1}),
    ),
    ([("x", 1), ("_id", 1)], _find(filter={"x": {"$gte": 1}}, projection={"x": 1})),
    ([("x", 1), ("_id", 1)], _find(filter={"x": {"$gte": 1}}, projection={"_id": 1})),
    ([("x", 1), ("_id", 1)], _find(filter={"x": {"$gte": 1}}, projection={"_id": 1, "x": 1})),
    # A filter the index scan checks on its keys (2026-12-09).
    ([("x", 1)], _find(filter={"x": {"$mod": [2, 1]}}, projection={"_id": 0, "x": 1})),
    (
        [("x", 1)],
        _find(
            filter={"x": {"$gt": 1, "$mod": [2, 1]}},
            projection={"_id": 0, "x": 1},
            skip=1,
            limit=1,
        ),
    ),
    ([("x", 1)], _find(filter={"x": {"$mod": [2, 1]}}, projection={"_id": 0, "z": "$x"})),
    # Bounds that are not points, one field: an `ixscan_generic` under the
    # projection (2026-12-13).
    ([("x", 1)], _find(filter={"x": {"$ne": 3}}, projection=COVERED)),
    ([("x", 1)], _find(filter={"x": {"$ne": 3}}, projection=COVERED, skip=1, limit=2)),
    ([("x", 1)], _find(filter={"x": {"$nin": [1, 3]}}, projection=COVERED)),
    ([("x", -1)], _find(filter={"x": {"$ne": 3}}, projection=COVERED)),
    ([("x", 1)], _find(filter={"x": {"$ne": 3}}, projection=COVERED, sort={"x": -1})),
    ([("x", 1)], _find(filter={"x": {"$ne": 3}}, projection=COVERED, sort={"x": 1})),
    ([("x", 1)], _find(filter={"x": {"$ne": 3, "$mod": [2, 0]}}, projection=COVERED)),
    ([("x", 1)], _find(filter={"x": {"$ne": 3}}, projection={"_id": 0, "z": "$x"})),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "keys,cmd", COVERED_FINDS, ids=lambda c: str(c if isinstance(c, list) else list(c.items())[1:])
)
def test_sbe_covered_find_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    keys: list,
    cmd: dict,
) -> None:
    """A `find` whose projection an index covers was explained in the
    classic shape under `queryFramework: "sbe"` until 2026-11-30; it now
    prints and runs as mongod's `makeBsonObj` of the key fields the
    `ixseek` reads into slots, with no `seek`, the skip under it and the
    limit over it."""
    ours = _built(rust_mongo, cmd, keys)
    assert ours == _built(mongod_rs_no_yield, cmd, keys)
    assert ours[3]["totalDocsExamined"] == 0


def _hinted_key(client: Any, hints: Any = None) -> str:
    cmd = {"find": "a", "filter": {"x": 1}}
    if hints is None:
        hints = {"ns": {"db": DB, "coll": "a"}, "allowedIndexes": [{"$natural": 1}]}
    e = _explained(client, cmd, {"indexHints": hints}, index=True)
    return e["queryPlanner"]["planCacheKey"]


@pytest.mark.backlog_fixed("RM-544")
def test_plan_cache_key_hashes_index_hints(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """A setting's `indexHints` moves mongod's `planCacheKey`; this server
    hashed the hints as unset."""
    assert _hinted_key(rust_mongo) == _hinted_key(mongod_rs_no_yield)


def _spec(*allowed: Any, coll: str = "a") -> dict:
    return {"ns": {"db": DB, "coll": coll}, "allowedIndexes": list(allowed)}


HINT_SHAPES = [
    _spec({"$natural": -1}),
    _spec("x_1"),
    _spec({"x": 1}),
    _spec({"x": -1.5, "y": "hashed"}),
    _spec({"x": 1}, "x_1", {"$natural": 1}),
    [_spec("x_1"), _spec({"y": 1}, coll="b")],
    _spec({"a.b": Int64(1)}, "a_rather_long_index_name_over_sixteen_bytes"),
]


@pytest.mark.backlog_fixed("RM-544")
@pytest.mark.parametrize("hints", HINT_SHAPES, ids=str)
def test_plan_cache_key_hashes_each_hint_shape(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    hints: Any,
) -> None:
    """Names, key patterns, `$natural` and several specs hash as mongod's
    `query_settings_hash.cpp` hashes them."""
    assert _hinted_key(rust_mongo, hints) == _hinted_key(mongod_rs_no_yield, hints)


def _optimization_time(client: Any) -> bool:
    e = _explained(client, {"find": "a", "filter": {"x": 1}}, None)
    return "optimizationTimeMillis" in e["queryPlanner"]


@pytest.mark.backlog_fixed("RM-545")
def test_find_explain_gives_optimization_time(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """A `find` explain lacked mongod's `optimizationTimeMillis`."""
    assert _optimization_time(rust_mongo) == _optimization_time(mongod_rs_no_yield)


COVERED_COMPUTED = [
    {"find": "a", "filter": {"x": 1}, "projection": {"_id": 0, "z": "$x"}},
    {"find": "a", "filter": {"x": 1}, "projection": {"_id": 0, "z": "$x", "x": 1}},
    {"find": "a", "filter": {"x": 1}, "projection": {"_id": 0, "z": "$x", "w": "$x"}},
    {
        "find": "a",
        "filter": {"x": {"$gt": 1}},
        "projection": {"_id": 0, "z": "$x"},
        "skip": 1,
        "limit": 2,
    },
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd", COVERED_COMPUTED, ids=lambda c: str({k: v for k, v in c.items() if k != "find"})
)
def test_sbe_computed_projection_of_a_key_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
) -> None:
    """A projection computing fields from an index key, over an `IXSCAN`
    with no fetch, was explained classic; it now prints and runs mongod's
    `newBsonObj` of the key's slots."""
    assert _built(rust_mongo, cmd, True) == _built(mongod_rs_no_yield, cmd, True)


HINTED_FINDS = [
    ([("x", 1), ("y", 1)], _find(filter={"x": {"$gt": 1}}, hint={"x": 1, "y": 1})),
    (
        [("x", 1), ("y", 1)],
        _find(
            filter={"x": {"$gt": 1}}, hint={"x": 1, "y": 1}, projection={"_id": 0, "x": 1, "y": 1}
        ),
    ),
    ([("x", 1), ("y", 1)], _find(filter={"x": {"$gt": 1}}, hint="x_1_y_1", skip=1, limit=2)),
    (
        [("x", 1), ("y", 1)],
        _find(
            filter={"x": {"$gt": 1}},
            hint={"x": 1, "y": 1},
            sort={"y": 1},
            projection={"_id": 0, "x": 1, "y": 1},
        ),
    ),
    ([("x", 1), ("y", 1)], _find(filter={}, hint={"x": 1, "y": 1})),
    ([("x", 1), ("y", 1)], _find(filter={"y": 1}, hint={"x": 1, "y": 1})),
    ([("x", 1), ("y", 1)], _find(filter={"x": {"$in": [1, 2]}}, hint={"x": 1, "y": 1})),
    ([("x", 1), ("y", 1)], _find(filter={"x": {"$gt": 1}}, hint={"$natural": 1})),
    ([("x", 1), ("y", 1)], _find(filter={"x": {"$gt": 1}}, hint={"_id": 1})),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "keys,cmd", HINTED_FINDS, ids=lambda c: str(c if isinstance(c, list) else list(c.items())[1:])
)
def test_sbe_hinted_find_is_mongods(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    keys: list,
    cmd: dict,
) -> None:
    """A `find` with a `hint` is the plan its hint chooses, explained and
    run in SBE as the same `find` without one: the plan the hinted index or
    `$natural` makes, its `queryHash` and `planCacheKey` hashing the hint.
    It was explained in the classic shape until 2026-12-14."""
    assert _built(rust_mongo, cmd, keys) == _built(mongod_rs_no_yield, cmd, keys)


def _stages(node: Any) -> list[str]:
    out: list[str] = []
    while isinstance(node, dict) and "stage" in node:
        out.append(node["stage"])
        for child in node.get("inputStages", []):
            out.append(_stages(child))  # type: ignore[arg-type]
        node = node.get("inputStage")
    return out


EXPLODED_SORTS = [
    ({"x": {"$in": [1, 2]}, "y": {"$in": [3, 4]}}, {"z": 1}),
    ({"x": {"$in": [1, 2]}, "y": 3}, {"z": 1}),
    ({"x": {"$in": [1, 2]}}, {"y": 1, "z": 1}),
    ({"x": {"$in": [1, 2]}}, {"y": 1, "z": 1, "x": 1}),
    ({"x": {"$in": [1, 2]}}, {"y": 1, "x": -1}),
    ({"x": {"$in": [1, 2]}, "y": 3}, {"y": 1, "z": 1}),
    ({"x": {"$in": [1, 2]}, "y": 3}, {"z": 1, "y": 1}),
    ({"x": 3, "y": {"$in": [1, 2]}}, {"z": 1}),
    ({"x": 3, "y": {"$in": [1, 2]}}, {"x": 1, "z": 1}),
    ({"x": {"$in": [1, 2]}}, {"y": 1}),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize("filter_,sort", EXPLODED_SORTS, ids=lambda c: str(c))
def test_a_sort_over_the_points_of_an_in_is_merged_only_when_it_is_the_fields_left(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    filter_: dict,
    sort: dict,
) -> None:
    """`explodeForSort` merges an `IXSCAN` per point of an `$in` only when
    the sort is the key fields left after the leading points, in order,
    points of one value left out: a sort that names a point field (`{y: 1,
    x: 1}` over `x_1_y_1`, `{y: 1, z: 1}` with `y: 3`) is a `SORT` over one
    scan. Found 2026-12-14 beside RM-543; the classic plan was a
    `SORT_MERGE` here."""
    cmd = {"find": "a", "filter": filter_, "sort": sort}

    def stages(client: Any) -> list:
        e = _explained(client, cmd, None, [("x", 1), ("y", 1), ("z", 1)])
        return _stages(e["queryPlanner"]["winningPlan"])

    assert stages(rust_mongo) == stages(mongod_rs_no_yield)


NATURAL_BACKWARD = [
    _find(hint={"$natural": -1}),
    _find(hint={"$natural": -1}, limit=2),
    _find(hint={"$natural": -1}, skip=2),
    _find(hint={"$natural": -1}, skip=1, limit=3),
    _find(filter={"x": {"$gt": 1}}, hint={"$natural": -1}),
    _find(filter={"x": {"$gt": 100}}, hint={"$natural": -1}),
    _find(hint={"$natural": -1}, projection={"x": 1}),
    _find(hint={"$natural": -1}, projection={"w": {"$add": ["$x", 1]}}),
    _find(hint={"$natural": -1}, sort={"y": 1}),
    _find(hint={"$natural": -1}, sort={"y": -1}, skip=1),
    _find(hint={"$natural": -1}, sort={"y": 1}, limit=3),
    _find(sort={"$natural": -1}),
    _find(filter={"x": {"$gt": 1}}, sort={"$natural": -1}, limit=2),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd", NATURAL_BACKWARD, ids=lambda c: str({k: v for k, v in c.items() if k != "find"})
)
def test_a_backward_natural_scan_is_explained_and_run_in_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
) -> None:
    """A `$natural: -1` hint or sort reads the collection backward: the
    plan of the forward scan under it, its `COLLSCAN` `backward` and the
    `scan` stage's first flag `false` (`... @"uuid" false false`). This
    server explained it in the classic shape. Fixed 2026-12-18."""
    assert _built(rust_mongo, cmd) == _built(mongod_rs_no_yield, cmd)


_PATHS = [{"x": i, "d": {"e": i, "f": i % 2}} for i in range(8)]
_PATH_ARRAYS = [{"x": i, "d": {"e": [i, i + 1]} if i % 2 else {"e": i}} for i in range(6)]
_DEEP = [{"x": i, "d": {"e": {"f": i}}} for i in range(6)]
PATH_INDEX_FINDS = [
    (_find(filter={"d.e": {"$gt": 2}}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": 2}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$in": [1, 3]}}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$gt": 1}}, skip=1, limit=2), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$gt": 1}}, projection={"x": 1}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$gt": 1}}, hint={"d.e": 1}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$gt": 1}}), [("d.e", 1)], _PATH_ARRAYS),
    (_find(filter={"d.e.f": {"$gt": 1}}), [("d.e.f", 1)], _DEEP),
    (_find(filter={"d.e": {"$gt": 1}}), [("d.e", -1)], _PATHS),
    (_find(filter={"d.e": {"$gt": 1}, "x": {"$gt": 2}}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$gt": 1}}, sort={"d.e": 1}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$gt": 1}}, sort={"d.e": -1}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$gt": 1}}, sort={"x": 1}), [("d.e", 1)], _PATHS),
    (_find(filter={"d.e": {"$ne": 1}}), [("d.e", 1)], _PATHS),
    (_find(filter={"x": {"$gt": 1}}), [("x", 1), ("d.e", 1)], _PATHS),
    (_find(filter={"x": {"$gt": 1}, "d.e": {"$gt": 2}}), [("x", 1), ("d.e", 1)], _PATHS),
    (_find(filter={"x": 1, "d.e": {"$gt": 1}}), [("x", 1), ("d.e", 1)], _PATHS),
    (
        _find(filter={"x": {"$in": [1, 2]}, "d.e": {"$gt": 1}}),
        [("x", 1), ("d.e", 1)],
        _PATHS,
    ),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd,index,docs",
    PATH_INDEX_FINDS,
    ids=lambda c: str({k: v for k, v in c.items() if k != "find"}) if isinstance(c, dict) else "",
)
def test_a_find_fetches_through_an_index_on_a_path_in_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
    index: list,
    docs: list,
) -> None:
    """An index on a path, alone or in a compound key, is read by an
    `ixseek` under the `nlj` of a fetch exactly as an index on a top-level
    field is (`[1] ixseek ... @"d.e_1"`); this server explained it in the
    classic shape. Fixed 2026-12-18."""
    assert _built(rust_mongo, cmd, index, docs) == _built(mongod_rs_no_yield, cmd, index, docs)


_STRINGS = [{"x": i, "y": str(i % 3) + "ab", "z": i} for i in range(8)]
_XY_KEYS = {"_id": 0, "x": 1, "y": 1}
STRING_BOUNDS = [
    (_find(filter={"x": {"$gt": 1}, "y": {"$gt": "1"}}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": "1ab"}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": ""}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$gte": ""}}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$lt": "2"}}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$gt": "a", "$lt": "c"}}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$in": ["1ab", "2ab"]}}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$ne": "1ab"}}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$nin": ["a", "b"]}}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$regex": "^1"}}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$regex": "^1"}}), _XY),
    (
        _find(filter={"x": {"$gt": 1}, "y": {"$gt": "a"}}, projection=_XY_KEYS),
        [("x", 1), ("y", -1)],
    ),
    (
        _find(filter={"y": {"$gt": "1"}, "x": {"$gt": 1}}, projection=_XY_KEYS),
        [("y", 1), ("x", 1)],
    ),
    (_find(filter={"y": {"$ne": "a"}, "x": {"$gt": 1}}, projection=_XY_KEYS), [("y", 1), ("x", 1)]),
    (_find(filter={"x": {"$gt": 1}, "y": ["a", "b"]}, projection=_XY_KEYS), _XY),
    (_find(filter={"x": {"$gt": 1}, "y": {"$in": ["a", 1, None]}}, projection=_XY_KEYS), _XY),
]


@pytest.mark.backlog_fixed("RM-543")
@pytest.mark.parametrize(
    "cmd,index",
    STRING_BOUNDS,
    ids=lambda c: str({k: v for k, v in c.items() if k != "find"}) if isinstance(c, dict) else "",
)
def test_an_ixscan_generic_prints_a_string_bound_as_its_key(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    cmd: dict,
    index: list,
) -> None:
    """The `IndexBounds(...)` an `ixscan_generic` prints writes each string
    bound of a plain index as `CollationKey(0x<its bytes in hex>)` (the
    empty string `CollationKey(0x)`), and a string inside an array or
    document as itself; this server printed the quoted string. Fixed
    2026-12-18."""
    assert _built(rust_mongo, cmd, index, _STRINGS) == _built(
        mongod_rs_no_yield, cmd, index, _STRINGS
    )
