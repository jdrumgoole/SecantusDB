"""Tests for RM-1101: aggregates whose line prints no `numInterruptChecks`
where mongod 8.2.11 (a one-member replica set, macOS arm64, time-based yields
off) prints one. Fixed, 2026-12-11: a `$lookup` on `localField` /
`foreignField` that is the whole pipeline (mongod's slot-based engine runs it:
the calls of its plan's `coscan` and `unwind` stages, one check in 128 of
each), and one with a find layer in front or classic stages behind it.
Fixed, 2026-12-11 too: the classic `$lookup` with a `pipeline` (a
sub-pipeline for each local document, or one cached for them all) and the
`$unwind` it absorbs, and one behind a blocking `$sort`. Fixed, 2026-12-12:
a `$project` the find layer takes ahead of a `$lookup`, and a `$lookup` over
a clustered foreign collection. Fixed, 2026-12-12 too: a `$lookup` over a
view, one whose sub-pipeline holds a `$lookup` or a `$unionWith`, and one
with both a `pipeline` and `localField`. Fixed, 2026-12-12 too: a
`$lookup` over a time-series collection, a `$limit` that cuts a
sub-pipeline short (the forced plan cache's trial) and a view of a
collection that is not there. Fixed, 2026-12-12 too: a contested join's plan
cache entry (a sub-pipeline's query is planned through the collection's
plan cache), a `$unionWith` of a view, with a pipeline or with a stage
after it, a `$match` the optimizer moves ahead of a nested `$lookup`, and a
plain `$lookup` beside one over a view or a time-series collection.
Fixed, 2026-12-13: an aggregate over a time-series collection (the buckets
read in order through a cursor stage and the unpacking stage), a
`$unionWith` of one, and a `pipeline` `$lookup` whose first correlated stage
is not its first (the sequential document cache over the stages ahead of
it). Fixed, 2026-12-13 too (rmchecks15): a time-series aggregate with a
`$sort`, a `$count` or counting `$group`, a slot-based `$group`, an
inclusion `$project` or a `$replaceRoot`, under a collation or beside an
index of the collection's own, and a `pipeline` `$lookup` whose cached
prefix holds a `$skip`, a `$limit` or an `$unwind`. Fixed, 2026-12-10: `$sample`
(through the random cursor or a top-k sorter), `$facet` (its tee buffer) and
`$unionWith` (a sub-pipeline with a checker of its own).

An SBE `$group` with stages after it that pass on one document for each
counted mongod's checks since 2026-12-10, its first batch returning every
group (`test_an_sbe_group_then_project_counts_its_interrupt_checks`)."""

from __future__ import annotations

import datetime
from typing import Any

import pytest

from tests.backlog.opdebug import logged, no_timed_yields, seed


def _checks(
    client: Any,
    is_mongod: bool,
    pipeline: list,
    setup: Any = seed,
    commands: tuple[str, ...] = ("aggregate",),
    coll: str = "c",
    **options: Any,
) -> list:
    with no_timed_yields(client):
        lines, _ = logged(
            client, is_mongod, setup, lambda d: list(d[coll].aggregate(pipeline, **options))
        )
    return [
        a.get("numInterruptChecks")
        for _, a in lines
        if next(iter(a.get("command", {})), "") in commands
    ]


_LOOKUP = [{"$lookup": {"from": "f", "localField": "x", "foreignField": "x", "as": "j"}}]


def _seed_lookup(n: int, m: int, index: bool = False, keys: str = "scalar") -> Any:
    """`n` local documents and `m` foreign ones; `keys`: scalar keys, or
    arrays of them in half the documents."""

    def key(i: int) -> Any:
        return [i % 5, (i * 3) % 7] if keys == "array" and i % 2 else i % 17

    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": key(i)} for i in range(n)])
        db.f.insert_many([{"_id": i, "x": key(i + 1)} for i in range(m)])
        if index:
            db.f.create_index("x")

    return setup


# (local, foreign, indexed, keys, options): mongod 8.2.11 (2026-12-11) joins
# by hash (a foreign collection of up to 10,000 documents, no index), by a
# nested loop (`allowDiskUse: false`) or by an indexed loop; each batch's
# count is the plan's stages' own (`coscan` and `unwind` calls, one check in
# 128 of each), a `getMore`'s the checks the cursor's stages make in it.
_JOINS = {
    "hash 12 over 3": (12, 3, False, "scalar", {}),
    "hash 300 over 3": (300, 3, False, "scalar", {}),
    "hash 12 over 600": (12, 600, False, "scalar", {}),
    "hash 300 over 1000 arrays": (300, 1000, False, "array", {}),
    "nested loop 100": (100, 50, False, "scalar", {"allowDiskUse": False}),
    "nested loop 300 arrays": (300, 200, False, "array", {"allowDiskUse": False}),
    "index 60": (60, 3, True, "scalar", {}),
    "index 64": (64, 3, True, "scalar", {}),
    "index 101": (101, 3, True, "scalar", {}),
    "index 131": (131, 3, True, "scalar", {}),
    "index 300": (300, 200, True, "scalar", {}),
    "index 300 arrays": (300, 200, True, "array", {}),
    "index 300 batches of 50": (300, 40, True, "scalar", {"batchSize": 50}),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_JOINS))
def test_an_aggregate_line_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A `$lookup` mongod runs whole in its slot-based engine checks for
    interrupt where its plan's `coscan` and `unwind` stages do, on every
    128th call each has had; the plan is the one `explain` prints, run over
    the rows each batch pulled (ported from `gen_lookup.cpp`), once fixed
    (it printed none)."""
    n, m, index, keys, options = _JOINS[label]
    setup = _seed_lookup(n, m, index, keys)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, _LOOKUP, setup, both, **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, _LOOKUP, setup, both, **options) == theirs


_PROJECT = {"$project": {"j": 1}}
_NONEMPTY = {"$match": {"j": {"$ne": []}}}
_FRONT = {"$match": {"x": {"$lte": 8}}}

# (local, foreign, indexed, pipeline): the plan of the `$lookup` is pulled by
# the cursor stage in buffers of 32, 64, ... rows when a classic stage follows
# it (`$cursor` then `$project`), and reads the rows a find layer in front
# (`$match`, `$skip`, `$limit`) hands it; mongod 8.2.11, 2026-12-11.
_AROUND = {
    "project after, 12": (12, 3, False, [*_LOOKUP, _PROJECT]),
    "project after, 31": (31, 3, True, [*_LOOKUP, _PROJECT]),
    "project after, 32": (32, 3, True, [*_LOOKUP, _PROJECT]),
    "project after, 64": (64, 3, True, [*_LOOKUP, _PROJECT]),
    "project after, 300": (300, 3, False, [*_LOOKUP, _PROJECT]),
    "project after, 1000 indexed": (1000, 50, True, [*_LOOKUP, _PROJECT]),
    "match after, 300": (300, 3, False, [*_LOOKUP, _NONEMPTY]),
    "addFields after, 300": (300, 3, False, [*_LOOKUP, {"$addFields": {"q": 1}}]),
    "match before, 300": (300, 200, True, [_FRONT, *_LOOKUP]),
    "limit before, 300": (300, 3, False, [{"$limit": 150}, *_LOOKUP]),
    "skip before, 1000": (1000, 50, True, [{"$skip": 20}, *_LOOKUP]),
    "match before and after, 1000": (1000, 50, True, [_FRONT, *_LOOKUP, _NONEMPTY]),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_AROUND))
def test_a_lookup_with_stages_around_it_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A `$lookup` mongod runs in its slot-based engine with a find layer in
    front checks for the rows that layer hands it, and with a classic stage
    behind it is pulled by the cursor stage, which loads its buffers (a
    global lock grant each) and ticks the stages' checker as for any read
    (it printed none)."""
    n, m, index, pipeline = _AROUND[label]
    setup = _seed_lookup(n, m, index)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


def _sub(stages: list, let: bool = True, foreign: str = "f") -> dict:
    spec: dict = {"from": foreign, "pipeline": stages, "as": "j"}
    if let:
        spec["let"] = {"v": "$x"}
    return {"$lookup": spec}


_MATCH_V = {"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}
_CORRELATED = _sub([_MATCH_V])
_UNCORRELATED = _sub([{"$match": {"y": 1}}], let=False)
_UNWIND = {"$unwind": "$j"}

# (local, foreign, indexed, pipeline): the sub-pipeline of a classic `$lookup`
# is planned and run for each local document (the first two runs of its query
# are trials of the plan cache, which `setForcePlanCache` turns on for a
# single plan too), its stages ticking the one checker of the `$lookup`'s own
# expression context; one that no `let` variable reaches is run once, and a
# cache stage serves the rest. mongod 8.2.11, 2026-12-11.
_PIPELINES = {
    "correlated, 1": (1, 12, False, [_CORRELATED]),
    "correlated, 2": (2, 12, False, [_CORRELATED]),
    "correlated, 3": (3, 12, False, [_CORRELATED]),
    "correlated, 12": (12, 12, False, [_CORRELATED]),
    "correlated, 12 indexed": (12, 12, True, [_CORRELATED]),
    "correlated, many foreign": (12, 1000, False, [_CORRELATED]),
    "correlated, 300 spans a getMore": (300, 12, True, [_CORRELATED]),
    "correlated, sub-pipeline stages": (30, 40, True, [_sub([_MATCH_V, {"$project": {"y": 1}}])]),
    "correlated, sub-pipeline limit": (30, 40, True, [_sub([_MATCH_V, {"$limit": 1}])]),
    "uncorrelated, 1": (1, 12, False, [_UNCORRELATED]),
    "uncorrelated, 12": (12, 12, False, [_UNCORRELATED]),
    "uncorrelated, 300": (300, 12, False, [_UNCORRELATED]),
    "uncorrelated, 300, many foreign": (300, 1000, False, [_UNCORRELATED]),
    "uncorrelated, empty pipeline": (300, 12, False, [_sub([], let=False)]),
    "correlated, unwound": (30, 40, False, [_CORRELATED, _UNWIND]),
    "correlated, unwound, 300": (300, 40, False, [_CORRELATED, _UNWIND]),
    "uncorrelated, unwound": (300, 40, False, [_UNCORRELATED, _UNWIND]),
    "unwound, then project": (300, 40, True, [_CORRELATED, _UNWIND, {"$project": {"j.y": 1}}]),
    "unwound, keeping empty": (
        40,
        40,
        False,
        [_CORRELATED, {"$unwind": {"path": "$j", "preserveNullAndEmptyArrays": True}}],
    ),
    "unwound, then limit": (40, 40, False, [_CORRELATED, _UNWIND, {"$limit": 5}]),
    "project after": (300, 40, True, [_CORRELATED, {"$project": {"x": 1}}]),
    "match after": (300, 40, False, [_CORRELATED, {"$match": {"j": {"$ne": []}}}]),
    "project before": (300, 40, False, [{"$project": {"x": 1}}, _CORRELATED]),
    "match before": (300, 40, True, [{"$match": {"y": 1}}, _CORRELATED]),
    "limit before": (300, 40, False, [{"$limit": 20}, _CORRELATED]),
    "skip before": (300, 40, False, [{"$skip": 10}, _CORRELATED]),
    "limit after": (30, 12, False, [_CORRELATED, {"$limit": 4}]),
    "two lookups": (10, 12, False, [_CORRELATED, _CORRELATED]),
}


def _seed_sub(n: int, m: int, index: bool) -> Any:
    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(n)])
        db.f.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(m)])
        if index:
            db.f.create_index("x")

    return setup


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_PIPELINES))
def test_a_pipeline_lookup_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A `$lookup` with a `pipeline` runs in the classic engine, a
    sub-pipeline for each local document (6 and 2 for each document over a
    foreign collection with no index, 3 for each with one, on mongod 8.2.11,
    2026-12-11; the Rust server printed none)."""
    n, m, index, pipeline = _PIPELINES[label]
    setup = _seed_sub(n, m, index)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


_BLOCKED = {
    "correlated, 12": (12, 40, False, [{"$sort": {"y": 1}}, _CORRELATED]),
    "correlated, 30": (30, 40, False, [{"$sort": {"y": 1}}, _CORRELATED]),
    "correlated, 300 spans a getMore": (300, 40, False, [{"$sort": {"y": 1}}, _CORRELATED]),
    "correlated, indexed": (30, 40, True, [{"$sort": {"y": 1}}, _CORRELATED]),
    "correlated, then a limit": (30, 40, False, [{"$sort": {"y": 1}}, {"$limit": 5}, _CORRELATED]),
    "correlated, then a project": (
        30,
        40,
        False,
        [{"$sort": {"y": 1}}, _CORRELATED, {"$project": {"j": 1}}],
    ),
    "correlated, then an unwind": (30, 40, False, [{"$sort": {"y": 1}}, _CORRELATED, _UNWIND]),
    "uncorrelated": (30, 40, False, [{"$sort": {"y": 1}}, _UNCORRELATED]),
    "an addFields": (12, 3, False, [{"$sort": {"y": 1}}, {"$addFields": {"q": 1}}]),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_BLOCKED))
def test_a_lookup_behind_a_blocking_sort_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A `$sort` ahead of a `$lookup` blocks: every document is read and
    sorted before the sub-pipelines run, and the stages after the plan pull
    its sorted rows through the cursor stage as they pull any plan's (67
    over thirty documents on mongod 8.2.11, 2026-12-11, as with no `$sort`;
    the Rust server printed none)."""
    n, m, index, pipeline = _BLOCKED[label]
    setup = _seed_sub(n, m, index)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


_SUB_SORTED = {
    "sort": [_MATCH_V, {"$sort": {"y": 1}}],
    "sort on the match's field": [_MATCH_V, {"$sort": {"x": 1}}],
    "sort on _id": [_MATCH_V, {"$sort": {"_id": -1}}],
    "sort then limit": [_MATCH_V, {"$sort": {"y": 1}}, {"$limit": 2}],
    "sort then project": [_MATCH_V, {"$sort": {"y": 1}}, {"$project": {"x": 1}}],
    "sort ahead of the match": [{"$sort": {"y": 1}}, _MATCH_V],
    "a later correlated match": [{"$match": {"y": 1}}, _MATCH_V],
    "a later correlated match and a project": [
        {"$match": {"y": 1}},
        _MATCH_V,
        {"$project": {"x": 1}},
    ],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("sizes", [(12, 40), (100, 300)], ids=["12 over 40", "100 over 300"])
@pytest.mark.parametrize("label", list(_SUB_SORTED))
def test_a_lookup_whose_sub_pipeline_sorts_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, sizes: tuple[int, int]
) -> None:
    """A `$lookup` whose own pipeline holds a `$sort` (the query layer takes
    it with the `$match` before it, or the optimizer moves the `$match`
    ahead of it) or a `$match` ahead of the correlated one (the optimizer
    joins the two, so no cache serves a prefix) counts as one without
    (31 over twelve documents on mongod 8.2.11, 2026-12-11; the Rust server
    printed none)."""
    pipeline = [_sub(_SUB_SORTED[label])]
    setup = _seed_sub(*sizes, False)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


_PROJECT_Y = {"$project": {"y": 1, "x": 1}}
_SORT_Y = {"$sort": {"y": 1}}

# The classic engine's blocking stages in a sub-pipeline: a `$group`, a
# `$count` and a `$sort` that follows a stage the query layer does not take
# in, each pulling every document its source has on its first `getNext` and
# then passing on its own, every call a tick of the `$lookup`'s checker.
# The optimizer moves a `$limit` and a `$skip` ahead of the stages that pass
# on one document for each, and a `$skip` and the `$limit` after it become a
# `$limit` of both counts and the `$skip`. mongod 8.2.11, 2026-12-11.
_BLOCKING = {
    "group": [_MATCH_V, {"$group": {"_id": "$y"}}],
    "group by _id": [_MATCH_V, {"$group": {"_id": "$_id", "c": {"$sum": 1}}}],
    "count": [_MATCH_V, {"$count": "n"}],
    "group of an uncorrelated match": [{"$match": {"y": 1}}, {"$group": {"_id": "$x"}}],
    "count of an uncorrelated match": [{"$match": {"y": 1}}, {"$count": "n"}],
    "group alone": [{"$group": {"_id": "$y"}}],
    "group of nothing": [{"$match": {"y": 9}}, {"$group": {"_id": "$y"}}],
    "sort behind a project": [_MATCH_V, _PROJECT_Y, _SORT_Y],
    "sort behind an addFields": [_MATCH_V, {"$addFields": {"q": 1}}, _SORT_Y],
    "sort behind a project, then a project": [_MATCH_V, _PROJECT_Y, _SORT_Y, _PROJECT_Y],
    "sort behind a project, then a limit": [_MATCH_V, _PROJECT_Y, _SORT_Y, {"$limit": 2}],
    "sort behind a project, a project and a limit": [
        _MATCH_V,
        _PROJECT_Y,
        _SORT_Y,
        _PROJECT_Y,
        {"$limit": 2},
    ],
    "sort behind a project, then a skip": [_MATCH_V, _PROJECT_Y, _SORT_Y, {"$skip": 1}],
    "sort behind a project, then a skip and a limit": [
        _MATCH_V,
        _PROJECT_Y,
        _SORT_Y,
        {"$skip": 1},
        {"$limit": 1},
    ],
    "sort behind a project, then a group": [
        _MATCH_V,
        _PROJECT_Y,
        _SORT_Y,
        {"$group": {"_id": "$y"}},
    ],
    "sort behind a project, then a count": [_MATCH_V, _PROJECT_Y, _SORT_Y, {"$count": "n"}],
    "group, then a sort": [_MATCH_V, {"$group": {"_id": "$y"}}, {"$sort": {"_id": 1}}],
    "group, then a skip": [_MATCH_V, {"$group": {"_id": "$_id"}}, {"$skip": 1}],
    "sort behind a project, then a second sort": [
        _MATCH_V,
        _PROJECT_Y,
        _SORT_Y,
        {"$sort": {"x": 1}},
    ],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("sizes", [(1, 40), (12, 40), (30, 40), (100, 40)], ids=lambda s: str(s))
@pytest.mark.parametrize("label", list(_BLOCKING))
def test_a_lookup_whose_sub_pipeline_blocks_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, sizes: tuple[int, int]
) -> None:
    """A `$lookup` whose own pipeline holds a `$group`, a `$count` or a
    `$sort` the query layer does not take counts the sub-pipelines' checks,
    the blocking stage's `getNext`s ticking the checker once more than a
    `$match` alone (31 over twelve documents on mongod 8.2.11, 2026-12-11,
    68 over thirty where a `$match` counts 67; the Rust server printed
    none)."""
    pipeline = [_sub(_BLOCKING[label])]
    setup = _seed_sub(*sizes, sizes[0] % 2 == 0)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


def _local(field: str, as_field: str) -> dict:
    return {"$lookup": {"from": "f", "localField": field, "foreignField": field, "as": as_field}}


# A `localField` `$lookup` the slot-based engine does not take (one with an
# `$unwind` after it, which the classic stage absorbs) runs as a
# sub-pipeline of one `$match` for each document; two the engine takes both
# make one plan, and one it takes ahead of a classic one is the plan under a
# cursor stage. Each `$lookup`'s sub-pipelines tick a checker of its own, and
# two of one query shape share the plan cache's entry. mongod 8.2.11,
# 2026-12-11.
_LOCALS = {
    "two lookups": [_local("x", "j"), _local("x", "k")],
    "a lookup and an unwind": [_local("x", "j"), {"$unwind": "$j"}],
    "two lookups and an unwind": [_local("x", "j"), _local("x", "k"), {"$unwind": "$k"}],
    "an unwound lookup, then a pipeline lookup": [
        _local("x", "j"),
        {"$unwind": "$j"},
        _sub([_MATCH_V]),
    ],
    "two unwound pipeline lookups": [_sub([_MATCH_V]), {"$unwind": "$j"}, _sub([_MATCH_V])],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("sizes", [(1, 3), (12, 40), (30, 3), (100, 3)], ids=lambda s: str(s))
@pytest.mark.parametrize("label", list(_LOCALS))
def test_a_lookup_followed_by_a_lookup_or_an_unwind_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, sizes: tuple[int, int]
) -> None:
    """A `localField` `$lookup` followed by another `$lookup` or by the
    `$unwind` it absorbs counts the checks mongod 8.2.11 makes (the Rust
    server printed none, 2026-12-11)."""
    pipeline = _LOCALS[label]
    setup = _seed_sub(*sizes, sizes[0] % 2 == 0)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


@pytest.mark.backlog_fixed("RM-1101")
def test_a_second_lookup_after_an_unwind_runs_only_for_the_documents_a_batch_returns(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """A `$lookup` behind an `$unwind` of another runs its sub-pipeline for
    each document the cursor returns, as the batch asks for them: 299 then
    398 over a hundred local documents (mongod 8.2.11, 2026-12-11). This
    server ran it for every document of the local one it had unwound at
    once, so the first batch counted 301 and the second 396: the same 697.
    Each unwound document now carries the sub-pipelines it owes
    (`agg_stream.rs`'s `Pull`) and they run as a batch pulls it."""
    pipeline = [_local("x", "j"), {"$unwind": "$j"}, _local("x", "k")]
    setup = _seed_sub(100, 40, False)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


def _grants(client: Any, is_mongod: bool, pipeline: list, setup: Any) -> list:
    """What each `aggregate` or `getMore` line says of its checks, its
    admissions and its global grants."""
    with no_timed_yields(client):
        lines, _ = logged(
            client, is_mongod, setup, lambda d: list(d.c.aggregate(pipeline)), prefix="grants"
        )
    return [
        (
            a.get("numInterruptChecks"),
            a.get("queues"),
            a.get("locks", {}).get("Global", {}).get("acquireCount"),
        )
        for _, a in lines
        if next(iter(a.get("command", {})), "") in ("aggregate", "getMore")
    ]


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", ["correlated", "indexed", "uncorrelated", "unwound"])
def test_a_pipeline_lookup_takes_two_global_grants_for_each_local_document(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """Each sub-pipeline of a classic `$lookup` is prepared under a global IS
    of its own and read under another, the cursor stage's load: two grants
    and two execution tickets for each local document (30 local documents:
    63 admissions and a global `r` of 62 on mongod 8.2.11, 2026-12-11; the
    Rust server took one of each for each, and made up the difference in
    checks, which matched). The runs after the plan cache's two trials
    follow the cached plan, one check for each scan it reads."""
    pipeline, index = {
        "correlated": ([_CORRELATED], False),
        "indexed": ([_CORRELATED], True),
        "uncorrelated": ([_UNCORRELATED], False),
        "unwound": ([_CORRELATED, _UNWIND], False),
    }[label]
    setup = _seed_sub(30, 40, index)
    theirs = _grants(mongod_rs, True, pipeline, setup)
    assert theirs and all(c is not None for c, _, _ in theirs), theirs
    assert _grants(rust_mongo, False, pipeline, setup) == theirs


_ID_ZERO = {
    "point": [{"$match": {"_id": 1}}],
    "miss": [{"$match": {"_id": 99}}],
    "project": [{"$match": {"_id": 1}}, {"$project": {"x": 1}}],
    "sort": [{"$match": {"_id": 1}}, {"$sort": {"x": 1}}],
    "group": [{"$match": {"_id": 1}}, {"$group": {"_id": "$y"}}],
    "count": [{"$match": {"_id": 1}}, {"$count": "n"}],
    "limit": [{"$match": {"_id": 1}}, {"$limit": 1}],
    "lookup": [{"$match": {"_id": 1}}, *_LOOKUP],
    "in": [{"$match": {"_id": {"$in": [1, 2]}}}],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_ID_ZERO))
def test_an_id_aggregate_with_batch_size_zero_makes_its_express_check_in_the_get_more(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """An `_id` point query's express executor is built when its first
    `getNext` asks, so an aggregate asked for no first batch (`batchSize:
    0`) makes the planning check in the `getMore`: 4 and then 5 on mongod
    8.2.11 (2026-12-11), where this server made it in the first reply (5 and
    then 4)."""
    pipeline = _ID_ZERO[label]
    both = ("aggregate", "getMore")
    setup = _seed_lookup(12, 8)
    theirs = _checks(mongod_rs, True, pipeline, setup, both, batchSize=0)
    assert len(theirs) == 2 and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, batchSize=0) == theirs


_ID_BESIDE = {
    "equality on an indexed field, sorted by it": (
        [{"$match": {"_id": 1, "x": 1}}, {"$sort": {"x": 1}}]
    ),
    "equality on an indexed field": [{"$match": {"_id": 1, "x": 1}}],
    "range on an indexed field, sorted descending": (
        [{"$match": {"_id": 1, "x": {"$gt": 0}}}, {"$sort": {"x": -1}}]
    ),
    "the other way round": [{"$match": {"x": 1, "_id": 1}}, {"$sort": {"x": 1}}],
    "an unindexed field, sorted by the indexed one": (
        [{"$match": {"_id": 1, "y": 1}}, {"$sort": {"x": 1}}]
    ),
    "ranges on both are still enumerated": (
        [{"$match": {"_id": {"$gt": 1}, "x": {"$gt": 1}}}, {"$sort": {"x": 1}}]
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_ID_BESIDE))
def test_an_id_equality_beside_an_indexed_predicate_enumerates_one_plan(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """Under an AND the first equality an index unique on its one field
    serves is the plan and every other index's assignment is cleared before
    the enumerator sees it (`stripUnneededAssignments`), a sort an index
    could return included: `{_id: 1, x: 1}` sorted by `x` over `_id_` and
    `x_1` counts 5, as unsorted, on mongod 8.2.11 (2026-12-11); this server
    counted 8, the enumerator's plans of both indexes."""
    pipeline = _ID_BESIDE[label]
    theirs = _checks(mongod_rs, True, pipeline)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline) == theirs


def _seed_groups(n: int) -> Any:
    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i, "y": i % 3, "w": i} for i in range(n)])
        db.c.create_index("x")

    return setup


# (documents, pipeline): mongod 8.2.11 (2026-12-10) counts 5, 5, 6, 8, 9, 6.
_GROUPED = {
    "3 groups": (12, [{"$group": {"_id": "$y"}}, {"$project": {"_id": 1}}]),
    "31 groups": (31, [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}]),
    "33 groups": (33, [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}]),
    "97 groups": (97, [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}]),
    "two stages after": (
        100,
        [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}, {"$set": {"q": 1}}],
    ),
    "computed key": (100, [{"$group": {"_id": {"$mod": ["$w", 50]}}}, {"$project": {"_id": 1}}]),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_GROUPED))
def test_an_sbe_group_then_project_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """An SBE `$group` with stages after it that pass on one document for
    each counted the cursor stage's buffers and each stage's `getNext`s, as
    mongod does, once fixed (it printed no count)."""
    n, pipeline = _GROUPED[label]
    theirs = _checks(mongod_rs, True, pipeline, _seed_groups(n))
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_groups(n)) == theirs


_MATCH_Z = {"a": [{"$match": {"z": 1}}]}
_TWO_FACETS = {"a": [{"$match": {"z": 1}}], "b": [{"$set": {"w": 2}}]}
_RANDOM = [{"$sample": {"size": 3}}]

# (documents, pipeline): what each counts on mongod 8.2.11 (2026-12-10) is
# noted by its mechanism, not by a constant here: the run compares.
_MODELLED = {
    # A top-k sorter over every document (the collection holds 100 or fewer,
    # or the sample is over 5% of it), each stage's `getNext` a tick.
    "sample sorter 12": (12, [{"$sample": {"size": 3}}]),
    "sample sorter 100": (100, [{"$sample": {"size": 100}}]),
    "sample sorter 300": (300, [{"$sample": {"size": 100}}]),
    "sample sorter by size 150": (150, [{"$sample": {"size": 15}}]),
    "sample after a match 300": (300, [{"$match": {"z": 1}}, {"$sample": {"size": 3}}]),
    # The record store's random cursor: no planner, one buffer.
    "sample random 101": (101, _RANDOM),
    "sample random 300": (300, _RANDOM),
    "sample random 700 size 35": (700, [{"$sample": {"size": 35}}]),
    "sample random then addFields": (300, _RANDOM + [{"$addFields": {"q": 1}}]),
    # The tee buffer, and pipelines sharing the command's checker.
    "facet 12": (12, [{"$facet": _MATCH_Z}]),
    "facet 100": (100, [{"$facet": _MATCH_Z}]),
    "facet 300": (300, [{"$facet": _MATCH_Z}]),
    "two facets 150": (150, [{"$facet": _TWO_FACETS}]),
    "two facets 700": (700, [{"$facet": _TWO_FACETS}]),
    "three facets 300": (
        300,
        [{"$facet": {**_TWO_FACETS, "c": [{"$project": {"x": 1}}, {"$match": {"y": 0}}]}}],
    ),
    "facet after addFields 300": (300, [{"$addFields": {"q": 1}}, {"$facet": _MATCH_Z}]),
    "facet after a match 150": (150, [{"$match": {"y": {"$lt": 2}}}, {"$facet": _TWO_FACETS}]),
    # A sub-pipeline of its own: its own checker, its own locks and loads.
    "union 12": (12, [{"$unionWith": "c"}]),
    "union 32": (32, [{"$unionWith": "c"}]),
    "union 100": (100, [{"$unionWith": "c"}]),
    "union 150": (150, [{"$unionWith": "c"}]),
    "union 700": (700, [{"$unionWith": "c"}]),
    "union of a small collection 150": (150, [{"$unionWith": "o"}]),
    "union of an empty collection 100": (100, [{"$unionWith": "e"}]),
    "union then union 300": (300, [{"$unionWith": "o"}, {"$unionWith": "c"}]),
    "addFields then union 300": (300, [{"$addFields": {"q": 1}}, {"$unionWith": "c"}]),
}


def _seed_aggregates(n: int) -> Any:
    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i, "y": i % 3, "z": i % 2} for i in range(n)])
        db.c.create_index("x")
        db.e.insert_one({"_id": 0})
        db.e.delete_one({"_id": 0})
        db.o.insert_many([{"_id": i, "x": i} for i in range(3)])

    return setup


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_MODELLED))
def test_a_sample_a_facet_and_a_union_count_their_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """Ported from mongod's source (`DocumentSourceSample`, `PipelineD::
    createRandomCursorExecutor`, `TeeBuffer`, `DocumentSourceFacet`,
    `DocumentSourceUnionWith`): each stage's `getNext` ticks its
    expression context's checker (a check every 128th), the cursor stage
    takes the global lock for each buffer it loads, a `$unionWith`'s
    sub-pipeline has a context of its own, and a random cursor is built
    with no planner."""
    n, pipeline = _MODELLED[label]
    theirs = _checks(mongod_rs, True, pipeline, _seed_aggregates(n))
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_aggregates(n)) == theirs


_OVER_NOTHING = {
    "addFields": [{"$addFields": {"q": 1}}],
    "two addFields": [{"$addFields": {"q": 1}}, {"$addFields": {"r": 1}}],
    "sample": [{"$sample": {"size": 3}}],
    "match": [{"$match": {"x": 1}}],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_OVER_NOTHING))
def test_an_aggregate_over_a_missing_collection_has_no_cursor_stage(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """Over a collection that is not there mongod's pipeline has no cursor
    stage: no buffer takes the global lock and no `getNext` ticks, so
    `[{$addFields}]` makes 3 checks, as `[{$match}]` does, not 4 (8.2.11,
    2026-12-10)."""

    def setup(db: Any) -> None:
        db.create_collection("other")

    theirs = _checks(mongod_rs, True, _OVER_NOTHING[label], setup)
    assert theirs == [3], theirs
    assert _checks(rust_mongo, False, _OVER_NOTHING[label], setup) == theirs


@pytest.mark.backlog_fixed("RM-1101")
def test_a_lookup_whose_joined_arrays_fill_the_pulled_buffers_by_their_bytes(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """The cursor stage's buffers behind a slot-based `$lookup` are cut by
    their bytes as well as their rows: 200 results each holding a joined
    array of 300 documents, then a `$project`, count 13 on the `aggregate`
    and 6 on the `getMore` on mongod 8.2.11 (2026-12-11); this server's
    `getMore` counted 4 until 2026-12-12, when its buffers were cut by what
    `Document::getApproximateSize()` adds up (`doc_size`), as the cursor
    stage's are (4 MB, a joined document a `Value` over a `Document` over its
    storage and BSON): the `getMore` jumps from 4 to 6 between 282 and 286
    joined documents on both servers."""

    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": 1} for i in range(200)])
        db.f.insert_many([{"_id": i, "x": 1} for i in range(300)])

    pipeline = [*_LOOKUP, _PROJECT]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize(
    "front",
    [
        [{"$project": {"x": 1}}],
        [{"$project": {"y": 0}}],
        [{"$match": {"y": {"$gte": 10}}}, {"$project": {"x": 1}}],
        [{"$sort": {"y": -1}}, {"$project": {"x": 1}}],
    ],
    ids=["inclusion", "exclusion", "match then project", "sort then project"],
)
def test_a_lookup_behind_a_find_layer_projection_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, front: list
) -> None:
    """A `$project` the query layer takes ahead of a `$lookup` (150 local
    documents, 40 foreign): mongod 8.2.11 counts 5 on the `aggregate` and 4
    on the `getMore` (2026-12-12); this server printed none, for its `$lookup`
    counting had left the pipelines whose find layer projects out."""

    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i % 3, "y": i} for i in range(150)])
        db.f.insert_many([{"_id": i, "x": i % 3} for i in range(40)])

    pipeline = [*front, *_LOOKUP]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


@pytest.mark.backlog_fixed("RM-1101")
def test_a_lookup_over_a_clustered_foreign_collection_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """A `$lookup` on `localField` whose foreign collection is clustered by
    `_id` (150 local documents, 40 foreign): mongod 8.2.11 counts 5 on the
    `aggregate` and 4 on the `getMore` (2026-12-12), as over a plain one; this
    server printed none, for `lookup_joins` built no plan for it. The foreign
    collection's scan is the plan of a plain one's, and a join on `_id` or
    on an index of its own is as well (2026-12-12)."""

    def setup(db: Any) -> None:
        db.create_collection("f", clusteredIndex={"key": {"_id": 1}, "unique": True})
        db.c.insert_many([{"_id": i, "x": i % 3} for i in range(150)])
        db.f.insert_many([{"_id": i, "x": i % 3} for i in range(40)])

    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, _LOOKUP, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, _LOOKUP, setup, both) == theirs


def _seed_foreign(n: int = 300, m: int = 40) -> Any:
    """`n` local documents, `m` foreign ones and views over them."""

    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(n)])
        db.f.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(m)])
        db.o.insert_many([{"_id": i, "x": i} for i in range(3)])
        db.create_collection("v", viewOn="f", pipeline=[{"$match": {}}])
        db.create_collection(
            "v2", viewOn="f", pipeline=[{"$match": {"y": {"$lt": 2}}}, {"$project": {"x": 1}}]
        )
        db.create_collection("vv", viewOn="v2", pipeline=[{"$addFields": {"q": 1}}])

    return setup


def _lookup(from_: str, **spec: Any) -> list:
    return [{"$lookup": {"from": from_, "as": "j", **spec}}]


_LET_X = {"let": {"v": "$x"}}
_EQ_X = {"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}

# mongod 8.2.11 (2026-12-12) runs a `$lookup` the slot-based engine does not
# take (a view, a `pipeline` beside `localField`, one in another's
# sub-pipeline) in the classic engine, a sub-pipeline for each local
# document: the view's stages first, then the `$match` `localField` makes
# (`DocumentSourceLookUp::_resolvedPipeline`), then the lookup's own, with a
# cache over a prefix no `let` variable reaches only where there is no
# `localField`. A `$lookup` or `$unionWith` among the sub-pipeline's stages
# runs as one of the top level's does, with an expression context (and so a
# checker) rebuilt for each document it is given.
_CLASSIC_SHAPES = {
    "view": _lookup(from_="v", localField="x", foreignField="x"),
    "view with a project": _lookup(from_="v2", localField="x", foreignField="x"),
    "view over a view": _lookup(from_="vv", localField="x", foreignField="x"),
    "view with a pipeline": _lookup(from_="v2", **_LET_X, pipeline=[_EQ_X]),
    "view with an uncorrelated pipeline": _lookup(from_="v2", pipeline=[{"$match": {"y": 1}}]),
    "view then unwind": [
        *_lookup(from_="v", localField="x", foreignField="x"),
        {"$unwind": "$j"},
    ],
    "pipeline beside localField": _lookup(from_="f", localField="x", foreignField="x", pipeline=[]),
    "pipeline beside localField with a project": _lookup(
        from_="f", localField="x", foreignField="x", pipeline=[{"$project": {"y": 1}}]
    ),
    "pipeline beside localField with let": _lookup(
        from_="f",
        localField="x",
        foreignField="x",
        **{"let": {"v": "$y"}},
        pipeline=[{"$match": {"$expr": {"$eq": ["$y", "$$v"]}}}],
    ),
    "pipeline beside localField then unwind": [
        *_lookup(from_="f", localField="x", foreignField="x", pipeline=[]),
        {"$unwind": "$j"},
    ],
    "nested lookup on localField": _lookup(
        from_="f",
        **_LET_X,
        pipeline=[_EQ_X, *_lookup(from_="f", localField="x", foreignField="x")],
    ),
    "nested lookup on a view": _lookup(
        from_="f",
        **_LET_X,
        pipeline=[_EQ_X, *_lookup(from_="v", localField="x", foreignField="x")],
    ),
    "nested pipeline lookup": _lookup(
        from_="f",
        **_LET_X,
        pipeline=[
            _EQ_X,
            *_lookup(
                from_="f",
                **{"let": {"w": "$y"}},
                pipeline=[{"$match": {"$expr": {"$eq": ["$y", "$$w"]}}}],
            ),
        ],
    ),
    "nested lookup then a project": _lookup(
        from_="f",
        **_LET_X,
        pipeline=[
            _EQ_X,
            *_lookup(from_="f", pipeline=[{"$match": {"y": 1}}]),
            {"$project": {"j": 1}},
        ],
    ),
    "nested lookup then an unwind": _lookup(
        from_="f",
        **_LET_X,
        pipeline=[
            _EQ_X,
            *_lookup(from_="f", pipeline=[{"$match": {"y": 1}}]),
            {"$unwind": "$j"},
        ],
    ),
    "nested lookup with no match ahead of it": _lookup(
        from_="f", pipeline=[*_lookup(from_="f", localField="x", foreignField="x")]
    ),
    "union": _lookup(from_="f", **_LET_X, pipeline=[_EQ_X, {"$unionWith": "o"}]),
    "union of a larger collection": _lookup(
        from_="f", **_LET_X, pipeline=[_EQ_X, {"$unionWith": "c"}]
    ),
    "union with nothing before it": _lookup(from_="f", pipeline=[{"$unionWith": "o"}]),
    "union beside localField": _lookup(
        from_="f", localField="x", foreignField="x", pipeline=[{"$unionWith": "o"}]
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_CLASSIC_SHAPES))
def test_a_classic_lookup_over_a_view_or_with_nested_stages_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """300 local documents and 40 foreign ones: a `$lookup` over a view
    counts 215 on the `aggregate` and 410 on the `getMore`, one beside
    `localField` and `pipeline` 215 and 410, one in another's sub-pipeline
    696 and 1,355, as mongod 8.2.11 does (2026-12-12; this server printed
    none)."""
    pipeline = _CLASSIC_SHAPES[label]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, _seed_foreign(), both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_foreign(), both) == theirs


def _time_series_setup(local: int, foreign: int, step: int = 1, meta: bool = True) -> Any:
    import datetime

    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i % 17} for i in range(local)])
        db.create_collection("t", timeseries={"timeField": "ts"})
        start = datetime.datetime(2026, 1, 1)
        db.t.insert_many(
            [
                {
                    "ts": start + datetime.timedelta(minutes=i * step),
                    "x": i % 17,
                    **({"meta": 1} if meta else {}),
                }
                for i in range(foreign)
            ]
        )

    return setup


_TS_SHAPES = {
    "300 documents, 40 measurements": (300, 40, 1, True),
    "one document": (1, 40, 1, True),
    "a bucket each": (40, 40, 60, False),
    "33 buckets": (60, 33 * 60, 60, False),
    "32 buckets": (60, 32 * 60, 60, False),
    "97 buckets": (30, 97, 61, False),
    "no meta field": (100, 200, 1, False),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_TS_SHAPES))
def test_a_lookup_over_a_time_series_collection_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A `$lookup` on `localField` whose foreign collection is a time-series
    one: mongod 8.2.11 (2026-12-12) runs it as over a view, the unpacking
    after a query over the buckets that is planned afresh for each local
    document, and counts 316 on the `aggregate` and 612 on the `getMore` over
    300 local documents and 40 measurements (this server counted 5 and 4)."""
    setup = _time_series_setup(*_TS_SHAPES[label])
    lookup = [{"$lookup": {"from": "t", "localField": "x", "foreignField": "x", "as": "j"}}]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, lookup, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, lookup, setup, both) == theirs


_SUB_LIMITS = {
    "limit 2": [{"$limit": 2}],
    "limit 1 after a match": [{"$match": {"y": {"$gte": 0}}}, {"$limit": 1}],
    "limit 3 behind a nested lookup": [
        {"$lookup": {"from": "f", "localField": "x", "foreignField": "x", "as": "k"}},
        {"$limit": 3},
    ],
}
_LET_X_EQ = [{"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}]


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_SUB_LIMITS))
@pytest.mark.parametrize("local", [3, 40, 300])
def test_a_limit_that_cuts_a_lookups_sub_pipeline_short_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, local: int
) -> None:
    """A `$limit` in the sub-pipeline ends it early; mongod 8.2.11's forced
    plan cache multi-plans even a single plan, a trial that stops at the
    limit (2026-12-12; this server was 1 or 2 checks off)."""
    pipeline = [
        {
            "$lookup": {
                "from": "f",
                "let": {"v": "$x"},
                "pipeline": [*_LET_X_EQ, *_SUB_LIMITS[label]],
                "as": "j",
            }
        }
    ]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, _seed_foreign(local), both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_foreign(local), both) == theirs


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("local", [1, 5, 40, 101])
@pytest.mark.parametrize("spec", [{"localField": "x", "foreignField": "x"}, {"pipeline": []}])
def test_a_lookup_over_a_view_of_a_missing_collection_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, local: int, spec: dict
) -> None:
    """The view's pipeline has no cursor stage to read; mongod 8.2.11 counts
    211 and none after over 101 local documents (2026-12-12; none here)."""

    def setup(db: Any) -> None:
        _seed_foreign(local)(db)
        db.create_collection("vm", viewOn="nothere", pipeline=[{"$addFields": {"q": 1}}])

    pipeline = [{"$lookup": {"from": "vm", "as": "j", **spec}}]
    theirs = _checks(mongod_rs, True, pipeline, setup)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup) == theirs


def _seed_indexed(db: Any) -> None:
    _seed_foreign()(db)
    db.i.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(40)])
    db.i.create_index("x")


def _seed_indexed_n(n: int) -> Any:
    def setup(db: Any) -> None:
        _seed_foreign(n)(db)
        db.i.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(40)])
        db.i.create_index("x")

    return setup


_IX_JOIN = {"from": "i", "localField": "x", "foreignField": "x", "as": "j"}
_NESTED_LOOKUP = {"$lookup": {"from": "f", "localField": "x", "foreignField": "x", "as": "k"}}


def _sub_lookup(stages: list) -> list:
    return [{"$lookup": {"from": "f", "let": {"v": "$x"}, "pipeline": stages, "as": "j"}}]


# mongod 8.2.11 (2026-12-12) plans a `$lookup` sub-pipeline's query through
# the collection's plan cache, as any query: a plan two indexes contest is
# tried for the first two runs of its shape and then served from the
# cache, one check for its scan; a single plan is tried the same way only
# because the `$lookup` forces the cache on. A `$unionWith`'s sub-pipeline
# resolves a view into its pipeline ahead of its own, and a stage after
# the union moves ahead of it, a copy at the end of its pipeline. A
# `$lookup` over a view or a time-series collection takes every `$lookup`
# of the pipeline out of the slot-based engine, and a view's lookup shares
# the entry of the collection's.
_FIXED_SHAPES = {
    "a contested join beside a match on _id": (
        [{"$lookup": {**_IX_JOIN, "pipeline": [{"$match": {"_id": {"$gte": 0}}}]}}],
        _seed_indexed,
    ),
    "a contested join, a range on another field": (
        [{"$lookup": {**_IX_JOIN, "pipeline": [{"$match": {"y": 1, "_id": {"$gte": 5}}}]}}],
        _seed_indexed,
    ),
    "a contested join under a limit": (
        [{"$lookup": {**_IX_JOIN, "pipeline": [{"$match": {"_id": {"$gte": 0}}}, {"$limit": 2}]}}],
        _seed_indexed,
    ),
    "a contested join under a sort": (
        [
            {
                "$lookup": {
                    **_IX_JOIN,
                    "pipeline": [{"$match": {"_id": {"$gte": 0}}}, {"$sort": {"y": 1}}],
                }
            }
        ],
        _seed_indexed,
    ),
    "a contested join under a group": (
        [
            {
                "$lookup": {
                    **_IX_JOIN,
                    "pipeline": [{"$match": {"_id": {"$gte": 0}}}, {"$group": {"_id": "$y"}}],
                }
            }
        ],
        _seed_indexed,
    ),
    "a contested join under a rooted or": (
        [{"$lookup": {**_IX_JOIN, "pipeline": [{"$match": {"$or": [{"_id": 1}, {"y": 2}]}}]}}],
        _seed_indexed,
    ),
    "a contested join, then an unwind": (
        [
            {"$lookup": {**_IX_JOIN, "pipeline": [{"$match": {"_id": {"$gte": 0}}}]}},
            {"$unwind": "$j"},
        ],
        _seed_indexed,
    ),
    "a contested join over few documents": (
        [{"$lookup": {**_IX_JOIN, "pipeline": [{"$match": {"_id": {"$gte": 0}}}]}}],
        _seed_indexed_n(5),
    ),
    "a union of a view in a sub-pipeline": (
        _sub_lookup([*_LET_X_EQ, {"$unionWith": "v"}]),
        _seed_foreign(),
    ),
    "a union with a pipeline in a sub-pipeline": (
        _sub_lookup(
            [*_LET_X_EQ, {"$unionWith": {"coll": "o", "pipeline": [{"$match": {"x": 1}}]}}]
        ),
        _seed_foreign(),
    ),
    "a union with a stage after it in a sub-pipeline": (
        _sub_lookup([*_LET_X_EQ, {"$unionWith": "o"}, {"$match": {"x": {"$gte": 0}}}]),
        _seed_foreign(),
    ),
    "a match behind a nested lookup, then a limit": (
        _sub_lookup([_NESTED_LOOKUP, *_LET_X_EQ, {"$limit": 3}]),
        _seed_foreign(),
    ),
    "a match behind a nested lookup, then a limit of one": (
        _sub_lookup([_NESTED_LOOKUP, *_LET_X_EQ, {"$limit": 1}]),
        _seed_foreign(),
    ),
    "a match behind a nested lookup, then a limit of 30": (
        _sub_lookup([_NESTED_LOOKUP, *_LET_X_EQ, {"$limit": 30}]),
        _seed_foreign(),
    ),
    "a union of a collection": ([{"$unionWith": "o"}], _seed_foreign()),
    "a union of a view": ([{"$unionWith": "v"}], _seed_foreign()),
    "a union of a view of a view": ([{"$unionWith": "vv"}], _seed_foreign()),
    "a union with a pipeline": (
        [{"$unionWith": {"coll": "o", "pipeline": [{"$match": {"x": 1}}]}}],
        _seed_foreign(),
    ),
    "a union with a transforming pipeline": (
        [{"$unionWith": {"coll": "o", "pipeline": [{"$addFields": {"q": 1}}]}}],
        _seed_foreign(),
    ),
    "a union, then a match": (
        [{"$unionWith": "o"}, {"$match": {"x": {"$gte": 0}}}],
        _seed_foreign(),
    ),
    "a union, then an addFields": (
        [{"$unionWith": "o"}, {"$addFields": {"q": 1}}],
        _seed_foreign(),
    ),
}


def _view_setup(local: int) -> Any:
    def setup(db: Any) -> None:
        _seed_foreign(local)(db)
        db.create_collection("vf", viewOn="f", pipeline=[{"$addFields": {"q": 1}}])

    return setup


_PLAIN_LOOKUP = {"$lookup": {"from": "f", "localField": "x", "foreignField": "x", "as": "j"}}
_VIEW_LOOKUP = {"$lookup": {"from": "vf", "localField": "x", "foreignField": "x", "as": "k"}}
_FIXED_SHAPES |= {
    "a plain lookup, then one over a view": ([_PLAIN_LOOKUP, _VIEW_LOOKUP], _view_setup(60)),
    "one over a view, then a plain lookup": ([_VIEW_LOOKUP, _PLAIN_LOOKUP], _view_setup(60)),
    "a plain lookup, then one over a view, few documents": (
        [_PLAIN_LOOKUP, _VIEW_LOOKUP],
        _view_setup(3),
    ),
    "two lookups over one view": (
        [_VIEW_LOOKUP, {"$lookup": {**_VIEW_LOOKUP["$lookup"], "as": "j2"}}],
        _view_setup(60),
    ),
    # A contested `$expr` equality is planned through its twin predicate
    # (`$_internalExprEq`), as the `find` planner does (322 and 609).
    "a contested join through let and an expr": (
        [
            {
                "$lookup": {
                    "from": "i",
                    "let": {"v": "$x"},
                    "pipeline": [*_LET_X_EQ, {"$match": {"_id": {"$gte": 0}}}],
                    "as": "j",
                }
            }
        ],
        _seed_indexed,
    ),
    "a plain lookup, then a pipeline lookup over a view": (
        [
            _PLAIN_LOOKUP,
            {"$lookup": {"from": "vf", "let": {"v": "$x"}, "pipeline": _LET_X_EQ, "as": "k"}},
        ],
        _view_setup(60),
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_FIXED_SHAPES))
def test_a_lookup_or_union_through_the_plan_cache_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """The shapes the open test below held until 2026-12-12 (a contested
    join's plan cache entry, a union of a view or with a pipeline or a
    stage after it, a limit behind a nested lookup the optimizer moves a
    match ahead of), and the neighbours measured with them: this server
    counted none, or 1 to 4 checks off."""
    pipeline, setup = _FIXED_SHAPES[label]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("local", [5, 60, 300])
def test_a_plain_lookup_ahead_of_a_time_series_lookup_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, local: int
) -> None:
    """A time-series collection is a view to the executor's secondary
    namespaces, so the plain `$lookup` ahead of a lookup of it runs in the
    classic engine too: mongod 8.2.11 counts 523 and 1017 over 300
    documents (2026-12-12; this server counted 316 and 612)."""
    base = _time_series_setup(local, 40, 1, True)

    def setup(db: Any) -> None:
        base(db)
        db.f.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(40)])

    pipeline = [
        _PLAIN_LOOKUP,
        {"$lookup": {"from": "t", "localField": "x", "foreignField": "x", "as": "k"}},
    ]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


def _seed_one_unwinding(db: Any) -> None:
    db.c.insert_many([{"_id": i, "x": i} for i in range(3)])
    db.o.insert_one({"_id": 0})


_UNION_UNWINDING = {
    "$unionWith": {
        "coll": "o",
        "pipeline": [
            {"$project": {"t": [{"a": j} for j in range(200)]}},
            {"$unwind": "$t"},
            {"$replaceRoot": {"newRoot": "$t"}},
        ],
    }
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("limit", [150, 30, 201])
def test_a_limit_behind_a_union_that_unwinds_one_document_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, limit: int
) -> None:
    """A `$limit` stops asking its source once it has its count, and
    mongod's `getNext` pulls one document through the union's sub-pipeline
    at a time: its `$unwind` is not asked for the burst it would make past
    the limit (4 in the `getMore` on mongod 8.2.11, 2026-12-12; this server
    counted 5)."""
    pipeline = [_UNION_UNWINDING, {"$limit": limit}]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, _seed_one_unwinding, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_one_unwinding, both) == theirs


def _documents_union(n: int, *tail: dict) -> dict:
    docs = [{"a": i % 7, "b": i} for i in range(n)]
    return {"$unionWith": {"pipeline": [{"$documents": docs}, *tail]}}


_UNION_BLOCKING = {
    "sort": [{"$sort": {"b": -1}}],
    "group": [{"$group": {"_id": "$a", "n": {"$sum": 1}}}],
    "sort then project": [{"$sort": {"b": -1}}, {"$project": {"a": 1}}],
    "group then sort": [{"$group": {"_id": "$a", "n": {"$sum": 1}}}, {"$sort": {"n": 1}}],
    "project then sort": [{"$project": {"a": 1}}, {"$sort": {"b": -1}}],
    "sort then limit": [{"$sort": {"b": -1}}, {"$limit": 5}],
    "count": [{"$count": "k"}],
    "sort then skip": [{"$sort": {"b": -1}}, {"$skip": 2}],
    "match then sort": [{"$match": {"a": 1}}, {"$sort": {"b": -1}}],
    "sort then skip and limit": [{"$sort": {"b": -1}}, {"$skip": 5}, {"$limit": 4}],
    "group then group": [
        {"$group": {"_id": "$a", "n": {"$sum": 1}}},
        {"$group": {"_id": None, "t": {"$sum": "$n"}}},
    ],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("size", [0, 2, 130, 300])
@pytest.mark.parametrize("batch", [None, 7])
@pytest.mark.parametrize("label", list(_UNION_BLOCKING))
def test_a_blocking_stage_in_a_documents_union_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, batch: Any, size: int
) -> None:
    """A `$sort` or `$group` in a `$documents` union's pipeline pulls the
    stages ahead of it for every document and once more for the end, in its
    first `getNext`, and answers each pull of the cursor with the calls of
    the stages from the last blocking one; the sub-pipeline's checker is its
    own (mongod 8.2.11, 2026-12-12; this server counted none)."""
    pipeline = [_documents_union(size, *_UNION_BLOCKING[label])]
    options = {"batchSize": batch} if batch else {}
    setup = _seed_join(5, 3)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, **options) == theirs


def _lookup_to(as_: str = "j", **spec: Any) -> dict:
    return {
        "$lookup": {
            "from": "f",
            "localField": "x",
            "foreignField": "x",
            "as": as_,
            **spec,
        }
    }


_UNWIND = {"$unwind": "$j"}


def _seed_join(n: int, m: int, index: bool = False) -> Any:
    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(n)])
        db.f.insert_many(
            [{"_id": i, "x": i % 17, "y": i % 3, "arr": [i % 4, (i + 1) % 4]} for i in range(m)]
        )
        if index:
            db.f.create_index("x")
        db.create_collection("v", viewOn="f", pipeline=[{"$match": {}}])

    return setup


# A `$match` on the field a `$lookup` unwinds is taken into the `$lookup`
# (`DocumentSourceLookUp::doOptimizeAt`, `_additionalFilter`): mongod 8.2.11
# runs the stage in the classic engine (`$LUM` is not SBE-compatible) with
# the predicates, minus the `as` prefix, joined to the sub-pipeline's own
# `$match`, so the `$match` is no stage of the pipeline (2026-12-12).
_ABSORBED = {
    "one match": [_lookup_to(), _UNWIND, {"$match": {"j.y": 1}}],
    "a range": [_lookup_to(), _UNWIND, {"$match": {"j.y": {"$gt": 0}}}],
    "two fields": [_lookup_to(), _UNWIND, {"$match": {"j.y": 1, "j.x": {"$lt": 9}}}],
    "an or": [_lookup_to(), _UNWIND, {"$match": {"$or": [{"j.y": 1}, {"j.x": 2}]}}],
    "two matches in a row": [
        _lookup_to(),
        _UNWIND,
        {"$match": {"j.y": 1}},
        {"$match": {"j.x": {"$lt": 5}}},
    ],
    "a match on the local document too": [
        _lookup_to(),
        _UNWIND,
        {"$match": {"y": 1, "j.y": 1}},
    ],
    "a local match between two": [
        _lookup_to(),
        _UNWIND,
        {"$match": {"j.y": 1}},
        {"$match": {"y": 1}},
        _lookup_to("k"),
        {"$unwind": "$k"},
    ],
    "a project between": [
        _lookup_to(),
        _UNWIND,
        {"$project": {"j": 1}},
        {"$match": {"j.y": 1}},
    ],
    "a stage after": [_lookup_to(), _UNWIND, {"$match": {"j.y": 1}}, {"$addFields": {"q": 1}}],
    "a limit after": [_lookup_to(), _UNWIND, {"$match": {"j.y": 1}}, {"$limit": 7}],
    "a pipeline lookup": [
        {
            "$lookup": {
                "from": "f",
                "let": {"v": "$x"},
                "pipeline": [{"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}],
                "as": "j",
            }
        },
        _UNWIND,
        {"$match": {"j.y": 1}},
    ],
    "a pipeline beside localField": [
        _lookup_to(pipeline=[{"$addFields": {"q": 1}}]),
        _UNWIND,
        {"$match": {"j.y": 1}},
    ],
    "two lookups of one shape": [
        _lookup_to(),
        _UNWIND,
        {"$match": {"j.y": 1}},
        _lookup_to("k"),
        {"$unwind": "$k"},
        {"$match": {"k.y": 2}},
    ],
    "two lookups, the second's match on both": [
        _lookup_to(),
        _UNWIND,
        {"$match": {"j.y": 1}},
        _lookup_to("k"),
        {"$unwind": "$k"},
        {"$match": {"k.y": 2, "j.x": 1}},
    ],
    "over a view": [_lookup_to(**{"from": "v"}), _UNWIND, {"$match": {"j.y": 1}}],
    # Taken in none of these: it would change what the stage returns.
    "an array predicate": [_lookup_to(), _UNWIND, {"$match": {"j.arr": 2}}],
    "an elemMatch": [_lookup_to(), _UNWIND, {"$match": {"j": {"$elemMatch": {"y": 1}}}}],
    "an expr": [_lookup_to(), _UNWIND, {"$match": {"$expr": {"$eq": ["$j.y", 1]}}}],
    "a preserved empty array": [
        _lookup_to(),
        {"$unwind": {"path": "$j", "preserveNullAndEmptyArrays": True}},
        {"$match": {"j.y": 1}},
    ],
    "an array index": [
        _lookup_to(),
        {"$unwind": {"path": "$j", "includeArrayIndex": "i"}},
        {"$match": {"j.y": 1}},
    ],
    "no unwind": [_lookup_to(), {"$match": {"j.y": 1}}],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_ABSORBED))
@pytest.mark.parametrize("size", [(12, 12, False), (300, 40, True), (300, 300, False)])
def test_a_match_on_an_unwound_lookup_field_counts_as_the_lookups_own(
    rust_mongo: Any, mongod_rs: Any, label: str, size: tuple[int, int, bool]
) -> None:
    """The `$match` mongod's `$lookup` takes into itself is no stage of the
    pipeline (274 and 348 over 300 and 40, where this server counted 279 and
    351 for it as a stage after the unwind; 2026-12-12), and the sub-pipeline
    it joins to is planned and cached as any other: two lookups whose queries
    differ in a constant share one entry. It also returns what it did."""
    pipeline = _ABSORBED[label]
    setup = _seed_join(*size)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


def _seed_union(n: int) -> Any:
    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i % 7} for i in range(n)])
        db.o.insert_many([{"_id": i, "x": i % 5} for i in range(40)])

    return setup


def _documents(k: int, *rest: dict) -> dict:
    return {
        "$unionWith": {
            "pipeline": [{"$documents": [{"a": j, "x": j % 4} for j in range(k)]}, *rest]
        }
    }


# A `$unionWith` with no collection reads `$documents`, which mongod makes
# four stages of: a `$queue` of one empty document, a `$project` of the array,
# an `$unwind` of it and a `$replaceRoot` of its elements, ticking the
# sub-pipeline's own checker, with no collection to lock or plan (r8.2.11
# `DocumentSourceDocuments::createFromBson`; 2026-12-12).
_COLLECTIONLESS = {
    f"{n} local, {k} documents{label}": ([_documents(k, *rest)], n)
    for n, k in ((5, 2), (5, 126), (5, 600), (300, 2), (300, 129), (300, 600))
    for label, rest in (
        ("", ()),
        (", a match", ({"$match": {"x": {"$gt": 1}}},)),
        (", a project", ({"$project": {"a": 1}},)),
        (", a limit", ({"$limit": 2},)),
        (", a skip and an addFields", ({"$skip": 1}, {"$addFields": {"q": 1}})),
    )
} | {
    "300 local, a match after": ([_documents(200), {"$match": {"x": 1}}], 300),
    "3 local, a match after": ([_documents(200), {"$match": {"x": 1}}], 3),
    "two unions": ([_documents(50), _documents(50)], 300),
    "a collection's then documents": ([{"$unionWith": "o"}, _documents(50)], 120),
    "an addFields after": ([_documents(3), {"$addFields": {"q": 1}}], 300),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_COLLECTIONLESS))
def test_a_union_of_documents_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """mongod 8.2.11 counts 9 and 7 over 300 documents and a `$unionWith`
    of two `$documents`, where this server counted none."""
    pipeline, n = _COLLECTIONLESS[label]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, _seed_union(n), both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_union(n), both) == theirs


def _seed_expr(n: int, *indexes: Any, arrays: bool = False) -> Any:
    def setup(db: Any) -> None:
        db.c.insert_many(
            [
                {
                    "_id": i,
                    "x": i % 5,
                    "y": i % 3,
                    "z": [i % 3, i % 4] if arrays else i % 2,
                    "w": {"a": i % 4},
                    "s": str(i % 3),
                }
                for i in range(n)
            ]
        )
        db.c.create_index("x")
        for spec in indexes:
            db.c.create_index(spec)

    return setup


_EXPR_E = {"$expr": {"$eq": ["$x", 3]}}
_EXPR_FINDS = {
    "an equality beside an _id range": (_EXPR_E | {"_id": {"$gte": 0}}, _seed_expr(12), {}),
    "an equality beside an indexed field": (_EXPR_E | {"y": 1}, _seed_expr(12, "y"), {}),
    "a range": ({"$expr": {"$lt": ["$x", 3]}, "_id": {"$gte": 0}}, _seed_expr(200), {}),
    "a range and an equality": (
        {"$expr": {"$and": [{"$gt": ["$x", 1]}, {"$lt": ["$x", 4]}]}, "y": 1},
        _seed_expr(12, "y"),
        {},
    ),
    "two of them": (
        {"$and": [_EXPR_E, {"$expr": {"$eq": ["$y", 1]}}]},
        _seed_expr(12, "y"),
        {},
    ),
    "beside an or": ({"$or": [{"x": 1}, {"y": 2}]} | _EXPR_E, _seed_expr(12, "y"), {}),
    "in an or": ({"$or": [_EXPR_E, {"y": 2}]}, _seed_expr(12, "y"), {}),
    "a compound index": (_EXPR_E | {"y": 1}, _seed_expr(12, [("x", 1), ("y", 1)]), {}),
    "a string": ({"$expr": {"$eq": ["$s", "1"]}, "y": 1}, _seed_expr(12, "s", "y"), {}),
    "a dotted path": ({"$expr": {"$eq": ["$w.a", 1]}, "y": 1}, _seed_expr(12, "w.a", "y"), {}),
    "a sort": (_EXPR_E | {"y": 1}, _seed_expr(12, "y"), {"sort": [("_id", 1)]}),
    "a limit": (_EXPR_E | {"y": 1}, _seed_expr(12, "y"), {"limit": 2}),
    "three indexes": (_EXPR_E | {"y": 1, "z": 1}, _seed_expr(12, "y", "z"), {}),
    # No twin: not an equality or a range on a field and a constant.
    "a field against a field": (
        {"$expr": {"$eq": ["$x", "$y"]}, "y": 1},
        _seed_expr(12, "y"),
        {},
    ),
    "a not-equal": ({"$expr": {"$ne": ["$x", 3]}, "y": 1}, _seed_expr(12, "y"), {}),
    "a multikey index": (
        {"$expr": {"$eq": ["$z", 1]}, "y": 1},
        _seed_expr(12, "z", "y", arrays=True),
        {},
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_EXPR_FINDS))
def test_a_find_through_an_expr_twin_counts_its_planning_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """mongod rewrites an `$expr` equality or range of a field and a
    constant into a twin predicate (`$_internalExprEq`, ...) the planner
    enumerates, beside the `$expr` that rechecks it: a contested one counts
    8 on each of its first two runs and 4 on the others (`{$expr: {$eq:
    ["$x", 3]}, _id: {$gte: 0}}` over `x_1`), where this server counted none
    on the first two (2026-12-12)."""
    flt, setup, options = _EXPR_FINDS[label]

    def counts(client: Any, is_mongod: bool) -> list:
        def run(db: Any) -> None:
            for _ in range(4):
                list(db.c.find(flt, **options))

        with no_timed_yields(client):
            lines, _ = logged(client, is_mongod, setup, run)
        return [
            a.get("numInterruptChecks")
            for _, a in lines
            if next(iter(a.get("command", {})), "") in ("find", "getMore")
        ]

    theirs = counts(mongod_rs, True)
    assert theirs and all(c is not None for c in theirs), theirs
    assert counts(rust_mongo, False) == theirs


_JOIN = _lookup_to()
_ABSORBING = {
    "a lookup and its unwind": [_JOIN, _UNWIND],
    "with a match it absorbs": [_JOIN, _UNWIND, {"$match": {"j.y": 1}}],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 5, 17])
@pytest.mark.parametrize("shape", [(40, 150, True), (40, 600, False), (40, 600, True)])
@pytest.mark.parametrize("label", list(_ABSORBING))
def test_a_lookup_that_took_an_unwind_in_asks_its_sub_pipeline_a_result_at_a_time(
    rust_mongo: Any, mongod_rs: Any, label: str, shape: tuple, batch: Any
) -> None:
    """`DocumentSourceLookUp::unwindResult` takes a sub-pipeline's first
    result and the one after it, to know whether more follow, and each
    result it returns takes the next: the checks of a sub-pipeline fall in
    the batch that pulls its results, not in the one that opened it (mongod
    8.2.11, 2026-12-12: one check off between the batches before)."""
    n, m, index = shape
    options = {"batchSize": batch} if batch else {}
    setup = _seed_join(n, m, index)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, _ABSORBING[label], setup, both, **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, _ABSORBING[label], setup, both, **options) == theirs


_BLOCKED_AFTER = {
    "sort": [{"$sort": {"_id": 1}}],
    "group": [{"$group": {"_id": "$j.x", "n": {"$sum": 1}}}],
    "sort then project": [{"$sort": {"_id": 1}}, {"$project": {"_id": 1}}],
    "sort then skip": [{"$sort": {"_id": 1}}, {"$skip": 3}],
    "group then sort": [{"$group": {"_id": "$j.x", "n": {"$sum": 1}}}, {"$sort": {"n": 1}}],
    "match then sort": [{"$match": {"j.y": 1}}, {"$sort": {"_id": 1}}],
    "count": [{"$count": "k"}],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 7])
@pytest.mark.parametrize(
    "shape", [(12, 3, False), (12, 40, True), (50, 40, True), (130, 20, False)]
)
@pytest.mark.parametrize("label", list(_BLOCKED_AFTER))
def test_a_blocking_stage_behind_a_lookup_that_took_an_unwind_in_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, shape: tuple, batch: Any
) -> None:
    """A `$sort` or `$group` behind a `$lookup` that took the `$unwind` after
    it in (a classic stage, one sub-pipeline for each local document, its
    checker shared) pulls every document through them in its first `getNext`
    (mongod 8.2.11, 2026-12-12: 31 over twelve documents; this server
    counted none)."""
    n, m, index = shape
    pipeline = [_JOIN, _UNWIND, *_BLOCKED_AFTER[label]]
    options = {"batchSize": batch} if batch else {}
    setup = _seed_join(n, m, index)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, **options) == theirs


_SBE_LOOKUP_TAILS = {
    "a group on the joined path": [{"$group": {"_id": "$j.x", "n": {"$sum": 1}}}],
    "a group on a local field": [{"$group": {"_id": "$x", "n": {"$sum": 1}}}],
    "a group on the id": [{"$group": {"_id": "$_id", "n": {"$sum": 1}}}],
    "a project then a sort": [{"$project": {"_id": 1, "j": 1}}, {"$sort": {"_id": 1}}],
    "a project, a sort and a limit": [
        {"$project": {"_id": 1, "j": 1}},
        {"$sort": {"_id": -1}},
        {"$limit": 9},
    ],
    "a project, a sort and a project": [
        {"$project": {"_id": 1, "j": 1}},
        {"$sort": {"_id": 1}},
        {"$project": {"_id": 1}},
    ],
    "an addFields then a sort": [
        {"$addFields": {"z": 1}},
        {"$sort": {"z": 1, "_id": 1}},
    ],
    "a project then a group": [
        {"$project": {"_id": 1, "j": 1}},
        {"$group": {"_id": "$_id", "n": {"$sum": 1}}},
    ],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 5])
@pytest.mark.parametrize(
    "shape", [(12, 3, False), (130, 40, False), (300, 40, True), (50, 600, True)]
)
@pytest.mark.parametrize("label", list(_SBE_LOOKUP_TAILS))
def test_a_group_or_a_sort_behind_a_lookup_the_slot_based_engine_runs_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, shape: tuple, batch: Any
) -> None:
    """A `$lookup` mongod runs in its slot-based engine with a `$group` on
    top of it (the engine takes the group too: the joins' own checks, 4
    over twelve documents) or with a `$project` and a `$sort` after it (the
    classic stages pull its rows through the cursor stage, the sort all of
    them: 5). This server printed none (mongod 8.2.11, 2026-12-12). A
    `$group` in the engine leaves the cursor open when a batch of its groups
    fills exactly."""
    n, m, index = shape
    pipeline = [_JOIN, *_SBE_LOOKUP_TAILS[label]]
    options = {"batchSize": batch} if batch else {}
    setup = _seed_join(n, m, index)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, **options) == theirs


def _seed_plain_union(db: Any) -> None:
    db.c.insert_many([{"_id": i} for i in range(5)])
    db.o.insert_many([{"_id": i} for i in range(300)])


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [2, 5, 7, 10, 11])
def test_a_union_ends_the_stages_ahead_of_it_when_the_cursor_reaches_it(
    rust_mongo: Any, mongod_rs: Any, batch: int
) -> None:
    """The call that opens a `$unionWith` asks the stages ahead of it down
    to the cursor stage, which answer with their ends: that tick falls in
    the batch that reaches the union, not at the pipeline's end (mongod
    8.2.11, 2026-12-12: the outer checker's 128th and 256th ticks fell a
    document earlier than this server's, a batch earlier at batches of 5)."""
    pipeline = [{"$unionWith": "o"}]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, _seed_plain_union, both, batchSize=batch)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_plain_union, both, batchSize=batch) == theirs


_AFTER_BLOCKING_IN_UNION = {
    "an unwind after a sort": [
        {"$sort": {"b": -1}},
        {"$addFields": {"q": [1, 2]}},
        {"$unwind": "$q"},
    ],
    "an unwind of a scalar after a sort": [{"$sort": {"b": -1}}, {"$unwind": "$a"}],
    "a match after a group": [
        {"$group": {"_id": "$a", "n": {"$sum": 1}}},
        {"$match": {"n": {"$gt": 20}}},
    ],
    "a match that keeps every group": [
        {"$group": {"_id": "$a", "n": {"$sum": 1}}},
        {"$match": {"n": {"$gt": 0}}},
    ],
    "a match and a limit after a sort": [
        {"$sort": {"b": -1}},
        {"$match": {"a": 1}},
        {"$limit": 3},
    ],
    "an unwind after a group": [
        {"$group": {"_id": "$a", "n": {"$push": "$b"}}},
        {"$unwind": "$n"},
    ],
    "an unwind and a skip after a sort": [
        {"$sort": {"b": -1}},
        {"$addFields": {"q": [1, 2]}},
        {"$unwind": "$q"},
        {"$skip": 7},
    ],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 5, 7])
@pytest.mark.parametrize("n", [5, 30, 200])
@pytest.mark.parametrize("label", list(_AFTER_BLOCKING_IN_UNION))
def test_a_stage_after_a_blocking_one_in_a_documents_union_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, n: int, batch: Any
) -> None:
    """A `$match` or an `$unwind` after the `$sort` or `$group` of a
    `$documents` union's pipeline: each pull of the cursor asks the stages
    from the blocking one for a document, a `$match` pulls its source until a
    document passes and an `$unwind` until it has a document to unwind, so
    the checks fall by the pulls (mongod 8.2.11, 2026-12-12: this server
    printed none)."""
    pipeline = [_documents_union(n, *_AFTER_BLOCKING_IN_UNION[label])]
    options = {"batchSize": batch} if batch else {}
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, _seed_join(5, 3), both, **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_join(5, 3), both, **options) == theirs


@pytest.mark.backlog_fixed("RM-1101")
def test_a_limit_behind_a_union_that_unwinds_one_document_in_batches_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """The sub-pipeline's checker fell one check off between the `getMore`s
    of a union behind a `$limit` read in batches of 7 (mongod 3 and 5 against
    4 and 4 on 8.2.11, 2026-12-12): the union's own checker ticked a batch
    late."""
    pipeline = [_UNION_UNWINDING, {"$limit": 250}]
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, _seed_one_unwinding, both, batchSize=7)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_one_unwinding, both, batchSize=7) == theirs


_TS_FIELD = {"$addFields": {"q": 1}}
_TS_SCAN = {
    "no stage, one bucket": ([], {}, (1, 40, 1, True)),
    "no stage, four buckets": ([], {}, (1, 200, 1, True)),
    "no stage, a bucket each": ([], {}, (1, 200, 61, False)),
    "no stage, 3,000 measurements": ([], {}, (1, 3000, 1, True)),
    "no stage, 3,000 buckets": ([], {}, (1, 3000, 61, False)),
    "no stage, in batches of 3": ([], {"batchSize": 3}, (1, 200, 1, True)),
    "no stage, in batches of 50": ([], {"batchSize": 50}, (1, 400, 1, True)),
    "an addFields": ([_TS_FIELD], {}, (1, 3000, 1, True)),
    "an addFields, a bucket each": ([_TS_FIELD], {}, (1, 3000, 61, False)),
    "an addFields, in batches": ([_TS_FIELD], {"batchSize": 50}, (1, 400, 1, True)),
    "a set and an unset": ([{"$set": {"q": 1}}, {"$unset": "x"}], {}, (1, 3000, 1, True)),
    "an exclusion project the unpacking takes in": (
        [{"$project": {"x": 0}}],
        {},
        (1, 3000, 1, True),
    ),
    "two exclusion projects": (
        [{"$project": {"x": 0}}, {"$project": {"q": 0}}],
        {},
        (1, 3000, 1, True),
    ),
    "an exclusion project behind a skip": (
        [{"$skip": 10}, {"$project": {"x": 0}}],
        {},
        (1, 3000, 1, True),
    ),
    "a skip": ([{"$skip": 500}], {}, (1, 3000, 1, True)),
    "a skip and a limit": ([{"$skip": 100}, {"$limit": 300}], {}, (1, 3000, 61, False)),
    "a limit behind an addFields": ([_TS_FIELD, {"$limit": 700}], {}, (1, 3000, 1, True)),
    "a limit the unpacking takes below it": ([{"$limit": 500}], {}, (1, 3000, 1, True)),
    "a small limit": ([{"$limit": 5}], {}, (1, 3000, 1, True)),
    "a match the unpacking takes in": ([{"$match": {"x": {"$lt": 5}}}], {}, (1, 3000, 1, True)),
    "a match that passes all": ([{"$match": {"x": {"$gte": 0}}}], {}, (1, 3000, 1, True)),
    "a match that passes none": ([{"$match": {"x": {"$gt": 100}}}], {}, (1, 3000, 1, True)),
    "a match, a bucket each": ([{"$match": {"x": {"$lt": 5}}}], {}, (1, 3000, 61, False)),
    "a match on a field the buckets never hold": (
        [{"$match": {"x": 3}}],
        {},
        (1, 250, 300, False),
    ),
    "a match then an addFields": (
        [{"$match": {"x": {"$lt": 5}}}, _TS_FIELD],
        {},
        (1, 3000, 1, True),
    ),
    "an addFields then a match the optimizer moves ahead of it": (
        [_TS_FIELD, {"$match": {"x": {"$lt": 5}}}],
        {},
        (1, 3000, 1, True),
    ),
    "a match behind an exclusion project of its field": (
        [{"$project": {"x": 0}}, {"$match": {"x": {"$lt": 5}}}],
        {"batchSize": 7},
        (1, 1300, 7, True),
    ),
    "an unwind": (
        [{"$addFields": {"arr": [1, 2, 3]}}, {"$unwind": "$arr"}],
        {},
        (1, 3000, 1, True),
    ),
    "an unwind in batches": (
        [{"$addFields": {"arr": [1, 2, 3]}}, {"$unwind": "$arr"}],
        {"batchSize": 100},
        (1, 400, 1, True),
    ),
    "an unwind of a field that is no array": ([{"$unwind": "$x"}], {}, (1, 3000, 1, True)),
    "an unwind then a match": (
        [{"$addFields": {"arr": [1, 2]}}, {"$unwind": "$arr"}, {"$match": {"arr": 2}}],
        {},
        (1, 3000, 61, False),
    ),
    "an unwind then a limit": (
        [{"$addFields": {"arr": [1, 2]}}, {"$unwind": "$arr"}, {"$limit": 700}],
        {},
        (1, 3000, 61, False),
    ),
    "an unwind of an empty array": (
        [{"$addFields": {"arr": []}}, {"$unwind": "$arr"}],
        {},
        (1, 3000, 61, False),
    ),
    "a match ahead of an exclusion project the unpacking leaves": (
        [{"$match": {"x": {"$lt": 5}}}, {"$project": {"meta": 0}}],
        {},
        (1, 3000, 1, True),
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_TS_SCAN))
def test_an_aggregate_of_a_time_series_collection_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A classic read of the buckets in order, unpacked, through stages
    whose calls are counted: mongod 8.2.11 (2026-12-13) resolves the
    collection as a view, takes the global lock for the view, for the
    buckets and for each buffer its cursor stage loads (32 buckets, then
    twice as many), and ticks the pipeline's checker for each `getNext` of
    the unpacking stage (one a measurement) and of the cursor stage (one a
    bucket); a `$match` the unpacking takes in as its event filter, or an
    exclusion `$project` (not both: the filter bars the projection and the
    projection the next `$match`), is no stage of its own. This server
    printed no count at all."""
    pipeline, options, shape = _TS_SCAN[label]
    setup = _time_series_setup(*shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "t", **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "t", **options) == theirs


_UNION_OF_TS = {
    "a union": ([{"$unionWith": "t"}], {}, (5, 40, 1, True)),
    "a union, in batches": ([{"$unionWith": "t"}], {"batchSize": 3}, (5, 200, 1, True)),
    "a union over many measurements": ([{"$unionWith": "t"}], {}, (5, 2000, 1, True)),
    "a union over many buckets": ([{"$unionWith": "t"}], {}, (5, 2000, 61, False)),
    "a union and many local documents": ([{"$unionWith": "t"}], {}, (300, 2000, 61, False)),
    "a union with a pipeline": (
        [{"$unionWith": {"coll": "t", "pipeline": [{"$match": {"x": {"$lt": 5}}}]}}],
        {},
        (5, 2000, 1, True),
    ),
    "a union with an addFields": (
        [{"$unionWith": {"coll": "t", "pipeline": [_TS_FIELD]}}],
        {"batchSize": 50},
        (40, 2500, 61, False),
    ),
    "a union after an addFields": (
        [{"$addFields": {"w": 1}}, {"$unionWith": "t"}],
        {},
        (5, 700, 1, True),
    ),
    "a union before an addFields": (
        [{"$unionWith": "t"}, {"$addFields": {"w": 1}}],
        {},
        (5, 700, 1, True),
    ),
    "a union before a skip": ([{"$unionWith": "t"}, {"$skip": 3}], {}, (5, 700, 1, True)),
    "a union before a match behind a stage of its pipeline": (
        [{"$unionWith": {"coll": "t", "pipeline": [_TS_FIELD]}}, {"$match": {"x": {"$lt": 9}}}],
        {},
        (5, 700, 1, True),
    ),
    "a union with a match, before a match": (
        [
            {"$unionWith": {"coll": "t", "pipeline": [{"$match": {"x": {"$lt": 9}}}]}},
            {"$match": {"x": {"$lt": 9}}},
        ],
        {},
        (5, 700, 1, True),
    ),
    "a union with two matches behind a stage": (
        [
            {
                "$unionWith": {
                    "coll": "t",
                    "pipeline": [
                        _TS_FIELD,
                        {"$match": {"x": {"$gt": 2}}},
                        {"$match": {"x": {"$lt": 9}}},
                    ],
                }
            },
            {"$match": {"x": {"$lt": 9}}},
        ],
        {},
        (5, 700, 1, True),
    ),
    "a union with a match behind a stage of its pipeline": (
        [{"$unionWith": {"coll": "t", "pipeline": [_TS_FIELD, {"$match": {"x": {"$lt": 9}}}]}}],
        {},
        (5, 700, 1, True),
    ),
    "a union and two matches": (
        [{"$unionWith": "t"}, {"$match": {"x": {"$lt": 9}}}, {"$match": {"x": {"$gt": 2}}}],
        {},
        (5, 700, 1, True),
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_UNION_OF_TS))
def test_a_union_of_a_time_series_collection_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """`$unionWith` of a time-series collection (mongod 8.2.11, 2026-12-13):
    the view's unpacking stage and the union's own, over a cursor stage on
    the buckets with a checker of its own, planned and locked when the
    cursor reaches the union (8 over 5 local documents and 40 measurements;
    this server printed none)."""
    pipeline, options, (local, foreign, step, meta) = _UNION_OF_TS[label]
    setup = _time_series_setup(local, foreign, step, meta)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, **options) == theirs


_PREFIX_LET = {"v": "$x", "w": "$y"}
_PREFIX_EQ = {"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}
_PREFIX_SHAPES = {
    "an addFields then one that reads the variable": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}],
        (30, 40),
    ),
    "an addFields then one that reads the variable, over 300": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}],
        (300, 40),
    ),
    "an addFields then one that reads the variable, over 12": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}],
        (12, 40),
    ),
    "two uncorrelated stages, then the variable": (
        [{"$addFields": {"w": 1}}, {"$set": {"w2": 2}}, {"$addFields": {"z": "$$v"}}],
        (30, 40),
    ),
    "the variable, then an uncorrelated stage": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}, {"$addFields": {"t": 3}}],
        (30, 40),
    ),
    "a project, then the variable": (
        [{"$project": {"x": 1}}, {"$addFields": {"z": "$$v"}}],
        (300, 40),
    ),
    "a match, then the variable": ([{"$match": {"y": 1}}, {"$addFields": {"z": "$$v"}}], (30, 40)),
    "an addFields that writes the field a match then reads": (
        [{"$addFields": {"x": {"$add": ["$x", 0]}}}, _PREFIX_EQ],
        (30, 40),
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_PREFIX_SHAPES))
def test_a_pipeline_lookup_behind_a_cached_prefix_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """The sequential document cache of a `$lookup`'s sub-pipeline stands
    behind the stages no `let` variable reaches (mongod 8.2.11, 2026-12-13):
    the first local document runs them and the cache keeps what they pass
    on, each later one reads the cache (a tick of the checker for each
    kept document and the end) and runs the stages behind it. This server
    printed none for a first correlated stage that is not the first."""
    stages, (n, m) = _PREFIX_SHAPES[label]
    pipeline = [{"$lookup": {"from": "f", "let": _PREFIX_LET, "pipeline": stages, "as": "j"}}]
    setup = _seed_foreign(n, m)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


def _blocking_setup(shape: tuple) -> Any:
    """The collection of a `_TS_BLOCKING` shape: `(local, measurements, step,
    meta)`, or `("custom", measurements, step[, indexes])` for string meta
    and string measurement fields, beside indexes of its own."""
    if shape[0] != "custom":
        return _time_series_setup(*shape)
    import datetime

    _, n, step, *rest = shape

    def setup(db: Any) -> None:
        db.create_collection("t", timeseries={"timeField": "ts", "metaField": "meta"})
        start = datetime.datetime(2026, 1, 1)
        db.t.insert_many(
            [
                {
                    "ts": start + datetime.timedelta(minutes=i * step),
                    "meta": f"m{i % 3}",
                    "x": i % 17,
                    "s": f"s{i % 40}",
                }
                for i in range(n)
            ]
        )
        for spec in rest[0] if rest else []:
            db.t.create_index(spec)

    return setup


_TS_BLOCKING = {
    "sort n=1 s=1 m=True": ([{"$sort": {"x": 1}}], {}, "t", (1, 1, 1, True)),
    "sort n=50 s=1 m=True": ([{"$sort": {"x": 1}}], {}, "t", (1, 50, 1, True)),
    "sort n=100 s=1 m=True": ([{"$sort": {"x": 1}}], {}, "t", (1, 100, 1, True)),
    "sort n=200 s=1 m=True": ([{"$sort": {"x": 1}}], {}, "t", (1, 200, 1, True)),
    "sort n=300 s=1 m=True": ([{"$sort": {"x": 1}}], {}, "t", (1, 300, 1, True)),
    "sort n=200 s=61 m=False": ([{"$sort": {"x": 1}}], {}, "t", (1, 200, 61, False)),
    "sort n=2000 s=1 m=True": ([{"$sort": {"x": 1}}], {}, "t", (1, 2000, 1, True)),
    "project n=1 s=1 m=True": ([{"$project": {"x": 1}}], {}, "t", (1, 1, 1, True)),
    "project n=50 s=1 m=True": ([{"$project": {"x": 1}}], {}, "t", (1, 50, 1, True)),
    "project n=100 s=1 m=True": ([{"$project": {"x": 1}}], {}, "t", (1, 100, 1, True)),
    "project n=200 s=1 m=True": ([{"$project": {"x": 1}}], {}, "t", (1, 200, 1, True)),
    "project n=300 s=1 m=True": ([{"$project": {"x": 1}}], {}, "t", (1, 300, 1, True)),
    "project n=200 s=61 m=False": ([{"$project": {"x": 1}}], {}, "t", (1, 200, 61, False)),
    "project n=2000 s=1 m=True": ([{"$project": {"x": 1}}], {}, "t", (1, 2000, 1, True)),
    "replaceRoot n=1 s=1 m=True": (
        [{"$replaceRoot": {"newRoot": "$$ROOT"}}],
        {},
        "t",
        (1, 1, 1, True),
    ),
    "replaceRoot n=50 s=1 m=True": (
        [{"$replaceRoot": {"newRoot": "$$ROOT"}}],
        {},
        "t",
        (1, 50, 1, True),
    ),
    "replaceRoot n=100 s=1 m=True": (
        [{"$replaceRoot": {"newRoot": "$$ROOT"}}],
        {},
        "t",
        (1, 100, 1, True),
    ),
    "replaceRoot n=200 s=1 m=True": (
        [{"$replaceRoot": {"newRoot": "$$ROOT"}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "replaceRoot n=300 s=1 m=True": (
        [{"$replaceRoot": {"newRoot": "$$ROOT"}}],
        {},
        "t",
        (1, 300, 1, True),
    ),
    "replaceRoot n=200 s=61 m=False": (
        [{"$replaceRoot": {"newRoot": "$$ROOT"}}],
        {},
        "t",
        (1, 200, 61, False),
    ),
    "replaceRoot n=2000 s=1 m=True": (
        [{"$replaceRoot": {"newRoot": "$$ROOT"}}],
        {},
        "t",
        (1, 2000, 1, True),
    ),
    "count n=1 s=1 m=True": ([{"$count": "c"}], {}, "t", (1, 1, 1, True)),
    "count n=200 s=1 m=True": ([{"$count": "c"}], {}, "t", (1, 200, 1, True)),
    "count n=200 s=61 m=False": ([{"$count": "c"}], {}, "t", (1, 200, 61, False)),
    "sort n=62": ([{"$sort": {"x": 1}}], {}, "t", (1, 62, 1, True)),
    "sort n=127": ([{"$sort": {"x": 1}}], {}, "t", (1, 127, 1, True)),
    "count n=2000 s=1 m=True": ([{"$count": "c"}], {}, "t", (1, 2000, 1, True)),
    "count n=2000 s=61 m=False": ([{"$count": "c"}], {}, "t", (1, 2000, 61, False)),
    "count n=7000 s=1 m=True": ([{"$count": "c"}], {}, "t", (1, 7000, 1, True)),
    "group null n=1 s=1 m=True": (
        [{"$group": {"_id": None, "c": {"$sum": 1}}}],
        {},
        "t",
        (1, 1, 1, True),
    ),
    "group null n=200 s=1 m=True": (
        [{"$group": {"_id": None, "c": {"$sum": 1}}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "group null n=200 s=61 m=False": (
        [{"$group": {"_id": None, "c": {"$sum": 1}}}],
        {},
        "t",
        (1, 200, 61, False),
    ),
    "group null n=2000 s=61 m=False": (
        [{"$group": {"_id": None, "c": {"$sum": 1}}}],
        {},
        "t",
        (1, 2000, 61, False),
    ),
    "sort 200 s61": ([{"$sort": {"x": 1}}], {}, "t", (1, 200, 61, False)),
    "project n=62": ([{"$project": {"x": 1}}], {}, "t", (1, 62, 1, True)),
    "project n=127": ([{"$project": {"x": 1}}], {}, "t", (1, 127, 1, True)),
    "project n=256": ([{"$project": {"x": 1}}], {}, "t", (1, 256, 1, True)),
    "project n=385": ([{"$project": {"x": 1}}], {}, "t", (1, 385, 1, True)),
    "rr n=62": ([{"$replaceWith": "$$ROOT"}], {}, "t", (1, 62, 1, True)),
    "rr n=127": ([{"$replaceWith": "$$ROOT"}], {}, "t", (1, 127, 1, True)),
    "rr n=300": ([{"$replaceWith": "$$ROOT"}], {}, "t", (1, 300, 1, True)),
    "project 2": ([{"$project": {"x": 1, "_id": 0}}], {}, "t", (1, 200, 1, True)),
    "project ts": ([{"$project": {"ts": 1}}], {}, "t", (1, 200, 1, True)),
    "project 2 stage": (
        [{"$project": {"x": 1}}, {"$project": {"x": 1}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "project then add": (
        [{"$project": {"x": 1}}, {"$addFields": {"w": 1}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "add then project": (
        [{"$addFields": {"w": 1}}, {"$project": {"w": 1}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "sort then limit": ([{"$sort": {"x": 1}}, {"$limit": 10}], {}, "t", (1, 200, 1, True)),
    "sort then skip": ([{"$sort": {"x": 1}}, {"$skip": 10}], {}, "t", (1, 200, 1, True)),
    "sort two keys": ([{"$sort": {"x": 1, "ts": -1}}], {}, "t", (1, 200, 1, True)),
    "sort meta": ([{"$sort": {"meta": 1}}], {}, "t", (1, 200, 1, True)),
    "match sort": (
        [{"$match": {"x": {"$lt": 5}}}, {"$sort": {"x": 1}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "add sort": ([{"$addFields": {"w": 1}}, {"$sort": {"w": 1}}], {}, "t", (1, 200, 1, True)),
    "sort project": ([{"$sort": {"x": 1}}, {"$project": {"x": 1}}], {}, "t", (1, 200, 1, True)),
    "sort add": ([{"$sort": {"x": 1}}, {"$addFields": {"w": 1}}], {}, "t", (1, 200, 1, True)),
    "sort batch 7": ([{"$sort": {"x": 1}}], {"batchSize": 7}, "t", (1, 100, 1, True)),
    "group count": ([{"$group": {"_id": None, "c": {"$sum": 1}}}], {}, "t", (1, 200, 1, True)),
    "group const": ([{"$group": {"_id": "k", "c": {"$sum": 1}}}], {}, "t", (1, 200, 1, True)),
    "group count then sort": (
        [{"$group": {"_id": None, "c": {"$sum": 1}}}, {"$sort": {"c": 1}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "group min": ([{"$group": {"_id": None, "c": {"$min": "$x"}}}], {}, "t", (1, 200, 1, True)),
    "group max meta": (
        [{"$group": {"_id": None, "c": {"$max": "$x"}}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "group sum x": ([{"$group": {"_id": None, "c": {"$sum": "$x"}}}], {}, "t", (1, 200, 1, True)),
    "group by x": ([{"$group": {"_id": "$x", "c": {"$sum": 1}}}], {}, "t", (1, 200, 1, True)),
    "group by x sum": (
        [{"$group": {"_id": "$x", "c": {"$sum": "$x"}}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "group by x avg": (
        [{"$group": {"_id": "$x", "c": {"$avg": "$x"}}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "group by x big": (
        [{"$group": {"_id": "$x", "c": {"$sum": 1}}}],
        {},
        "t",
        (1, 3000, 61, False),
    ),
    "match group": (
        [{"$match": {"x": {"$lt": 5}}}, {"$group": {"_id": "$x", "c": {"$sum": 1}}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "sort unwind": (
        [{"$addFields": {"a": [1, 2]}}, {"$sort": {"x": 1}}, {"$unwind": "$a"}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "sort match": (
        [{"$sort": {"x": 1}}, {"$match": {"x": {"$lt": 3}}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "sort limit skip": (
        [{"$sort": {"x": 1}}, {"$skip": 3}, {"$limit": 150}],
        {},
        "t",
        (1, 400, 1, True),
    ),
    "limit sort": ([{"$limit": 150}, {"$sort": {"x": 1}}], {}, "t", (1, 400, 1, True)),
    "skip sort": ([{"$skip": 5}, {"$sort": {"x": 1}}], {}, "t", (1, 400, 1, True)),
    "sort group": (
        [{"$sort": {"x": 1}}, {"$group": {"_id": "$x", "n": {"$sum": 1}}}],
        {},
        "t",
        (1, 400, 1, True),
    ),
    "add group": (
        [{"$addFields": {"w": 1}}, {"$group": {"_id": "$w", "n": {"$sum": 1}}}],
        {},
        "t",
        (1, 400, 1, True),
    ),
    "add group count": (
        [{"$addFields": {"w": 1}}, {"$group": {"_id": None, "n": {"$sum": 1}}}],
        {},
        "t",
        (1, 400, 1, True),
    ),
    "group n": (
        [{"$group": {"_id": "$x", "n": {"$sum": 1}}}],
        {"batchSize": 2},
        "t",
        (1, 400, 1, True),
    ),
    "group null min": (
        [{"$group": {"_id": None, "n": {"$min": "$x"}, "m": {"$max": "$x"}}}],
        {},
        "t",
        (1, 400, 1, True),
    ),
    "group sum 2": ([{"$group": {"_id": None, "n": {"$sum": 2}}}], {}, "t", (1, 400, 1, True)),
    "group count meta": (
        [{"$group": {"_id": "$meta", "n": {"$sum": 1}}}],
        {},
        "t",
        (1, 400, 1, True),
    ),
    "sort ties many": ([{"$sort": {"meta": 1, "x": 1}}], {}, "t", (1, 400, 1, True)),
    "sort unset": ([{"$sort": {"x": 1}}, {"$unset": "x"}], {}, "t", (1, 200, 1, True)),
    "sort project excl": (
        [{"$sort": {"x": 1}}, {"$project": {"w": 0}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "add then project n130": (
        [{"$addFields": {"w": 1}}, {"$project": {"w": 1}}],
        {},
        "t",
        (1, 130, 1, True),
    ),
    "project then add n64": (
        [{"$project": {"x": 1}}, {"$addFields": {"w": 1}}],
        {},
        "t",
        (1, 64, 1, True),
    ),
    "sort ts second": ([{"$sort": {"ts": 1, "x": 1}}], {}, "t", (1, 200, 1, True)),
    "project x w": ([{"$project": {"x": 1, "w": {"$add": ["$x", 1]}}}], {}, "t", (1, 200, 1, True)),
    "project nested": ([{"$project": {"a.b": 1}}], {}, "t", (1, 200, 1, True)),
    "project no id": (
        [{"$project": {"_id": 0, "x": 1}}, {"$limit": 150}],
        {},
        "t",
        (1, 400, 1, True),
    ),
    "project computed then sort": (
        [{"$project": {"x": 1, "w": {"$add": ["$x", 1]}}}, {"$sort": {"w": 1}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "project dotted first": (
        [{"$project": {"x": 1}}, {"$project": {"a.b": 1}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "project then unset": ([{"$project": {"x": 1}}, {"$unset": "x"}], {}, "t", (1, 200, 1, True)),
    "project w exclude id": (
        [{"$project": {"x": 1, "_id": 0}}],
        {"batchSize": 10},
        "t",
        (1, 400, 1, True),
    ),
    "project 3000": ([{"$project": {"x": 1}}], {}, "t", (1, 3000, 61, False)),
    "collation empty": ([], {"collation": {"locale": "en"}}, "t", (1, 200, 1, True)),
    "collation add": (
        [{"$addFields": {"w": 1}}],
        {"collation": {"locale": "en"}},
        "t",
        (1, 200, 1, True),
    ),
    "collation sort": (
        [{"$sort": {"x": 1}}],
        {"collation": {"locale": "en"}},
        "t",
        (1, 200, 1, True),
    ),
    "collation match": (
        [{"$match": {"x": {"$lt": 5}}}],
        {"collation": {"locale": "en"}},
        "t",
        (1, 200, 1, True),
    ),
    "hint natural": ([{"$addFields": {"w": 1}}], {"hint": {"$natural": 1}}, "t", (1, 200, 1, True)),
    "hint natural -1": (
        [{"$addFields": {"w": 1}}],
        {"hint": {"$natural": -1}},
        "t",
        (1, 200, 1, True),
    ),
    "hint natural sort": ([{"$sort": {"x": 1}}], {"hint": {"$natural": 1}}, "t", (1, 200, 1, True)),
    "meta addFields": ([{"$addFields": {"w": "$meta"}}], {}, "t", (1, 200, 1, True)),
    "meta project": ([{"$project": {"meta": 1}}], {}, "t", (1, 200, 1, True)),
    "meta project excl": ([{"$project": {"meta": 0}}], {}, "t", (1, 200, 1, True)),
    "meta match": ([{"$match": {"meta": 1}}], {}, "t", (1, 200, 1, True)),
    "meta sort": ([{"$sort": {"meta": 1}}], {}, "t", (1, 200, 1, True)),
    "meta set": ([{"$set": {"meta": 2}}], {}, "t", (1, 200, 1, True)),
    "meta unset": ([{"$unset": "meta"}], {}, "t", (1, 200, 1, True)),
    "meta group": ([{"$group": {"_id": "$meta", "n": {"$sum": 1}}}], {}, "t", (1, 200, 1, True)),
    "meta match add": (
        [{"$match": {"meta": 1}}, {"$addFields": {"w": 1}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "meta replaceRoot": (
        [{"$replaceRoot": {"newRoot": {"m": "$meta"}}}],
        {},
        "t",
        (1, 200, 1, True),
    ),
    "replaceRoot x": ([{"$replaceRoot": {"newRoot": {"m": "$x"}}}], {}, "t", (1, 200, 1, True)),
    "replaceWith x": ([{"$replaceWith": {"m": "$x"}}], {}, "t", (1, 200, 1, True)),
    "empty": ([], {}, "t", (1, 200, 1, True)),
    "empty collation": ([], {"collation": {"locale": "en"}}, "t", (1, 200, 1, True)),
    "empty collation simple": ([], {"collation": {"locale": "simple"}}, "t", (1, 200, 1, True)),
    "add": ([{"$addFields": {"w": 1}}], {}, "t", (1, 200, 1, True)),
    "add collation": (
        [{"$addFields": {"w": 1}}],
        {"collation": {"locale": "en"}},
        "t",
        (1, 200, 1, True),
    ),
    "sort": ([{"$sort": {"x": 1}}], {}, "t", (1, 200, 1, True)),
    "sort collation": (
        [{"$sort": {"x": 1}}],
        {"collation": {"locale": "en"}},
        "t",
        (1, 200, 1, True),
    ),
    "match": ([{"$match": {"x": {"$lt": 5}}}], {}, "t", (1, 200, 1, True)),
    "match collation": (
        [{"$match": {"x": {"$lt": 5}}}],
        {"collation": {"locale": "en"}},
        "t",
        (1, 200, 1, True),
    ),
    "match coll str": (
        [{"$match": {"meta": {"$lt": 5}}}],
        {"collation": {"locale": "en"}},
        "t",
        (1, 200, 1, True),
    ),
    "strmatch": ([{"$match": {"s": {"$gte": "s30"}}}], {}, "t", ("custom", 300, 1)),
    "strmatch coll": (
        [{"$match": {"s": {"$gte": "s30"}}}],
        {"collation": {"locale": "en"}},
        "t",
        ("custom", 300, 1),
    ),
    "strmatch coll numeric": (
        [{"$match": {"s": {"$gte": "s30"}}}],
        {"collation": {"locale": "en", "numericOrdering": True}},
        "t",
        ("custom", 300, 1),
    ),
    "sort s coll": (
        [{"$sort": {"s": 1}}],
        {"collation": {"locale": "en"}},
        "t",
        ("custom", 300, 1),
    ),
    "sort s": ([{"$sort": {"s": 1}}], {}, "t", ("custom", 300, 1)),
    "idx add": ([{"$addFields": {"w": 1}}], {}, "t", ("custom", 300, 1, [[("x", 1)]])),
    "idx match other": ([{"$match": {"s": "s3"}}], {}, "t", ("custom", 300, 1, [[("x", 1)]])),
    "idx sort": ([{"$sort": {"x": 1}}], {}, "t", ("custom", 300, 1, [[("x", 1)]])),
    "idx meta": (
        [{"$addFields": {"w": 1}}],
        {},
        "t",
        ("custom", 300, 1, [[("meta", 1), ("x", 1)]]),
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_TS_BLOCKING))
def test_a_time_series_aggregate_with_a_blocking_stage_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A `$sort`, a `$count` or a `$group` that counts, an inclusion
    `$project` and a `$replaceRoot` over a time-series collection (mongod
    8.2.11, 2026-12-13): the classic engine's `$cursor` and
    `$_internalUnpackBucket` (a `$project` the unpacking internalizes and a
    `$replaceRoot` of `$$ROOT` are no stage), a `$sort` or `$group` pulling
    every measurement on its first `getNext`, and `rewriteGroupStage`'s
    group over the buckets' own `control.count` in place of the unpacking
    (a tick for each bucket and none for each measurement); and a `$group`
    the slot-based engine runs with block processing, whose checks are the
    locks' (5, and 5 more for each `getMore`'s locks of the view and the
    buckets). This server printed no count for any of them."""
    pipeline, options, coll, shape = _TS_BLOCKING[label]
    setup = _blocking_setup(shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, coll, **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, coll, **options) == theirs


_PREFIX_BEHIND_LIMITS = {
    "a skip, then the match": ([{"$skip": 3}, _PREFIX_EQ], (30, 40)),
    "a limit, then the match": ([{"$limit": 10}, _PREFIX_EQ], (30, 40)),
    "a limit, then the variable": ([{"$limit": 10}, {"$addFields": {"z": "$$v"}}], (30, 40)),
    "a skip, then the variable": ([{"$skip": 5}, {"$addFields": {"z": "$$v"}}], (30, 40)),
    "an unwind, then the variable": (
        [{"$addFields": {"a": [1, 2]}}, {"$unwind": "$a"}, {"$addFields": {"z": "$$v"}}],
        (30, 40),
    ),
    "an addFields and a limit, then the variable": (
        [{"$addFields": {"w": 1}}, {"$limit": 7}, {"$addFields": {"z": "$$v"}}],
        (30, 40),
    ),
    "a limit over 300 documents": (
        [{"$limit": 150}, {"$addFields": {"z": "$$v"}}],
        (300, 200),
    ),
    "the variable, then a skip": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}, {"$skip": 5}],
        (30, 40),
    ),
    "the variable, then an unwind": (
        [
            {"$addFields": {"w": 1}},
            {"$addFields": {"z": "$$v", "a": [1, 2]}},
            {"$unwind": "$a"},
        ],
        (30, 40),
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_PREFIX_BEHIND_LIMITS))
def test_a_pipeline_lookup_whose_cached_prefix_skips_limits_or_unwinds_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """The cached prefix of a `$lookup`'s sub-pipeline may hold a `$skip`, a
    `$limit` or an `$unwind` (mongod 8.2.11, 2026-12-13): the first document
    runs it, the cache keeps what it passes on and each document reads that.
    This server printed none."""
    stages, (n, m) = _PREFIX_BEHIND_LIMITS[label]
    pipeline = [{"$lookup": {"from": "f", "let": _PREFIX_LET, "pipeline": stages, "as": "j"}}]
    setup = _seed_foreign(n, m)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


_SBE_ROWS = {
    "a match then a computed project": [
        {"$match": {"x": {"$lt": 9}}},
        {"$project": {"x": 1, "w": {"$add": ["$x", 1]}}},
    ],
    "a match then an inclusion project": [{"$match": {"x": {"$lt": 9}}}, {"$project": {"x": 1}}],
    "an inclusion project then a match": [{"$project": {"x": 1}}, {"$match": {"x": 1}}],
    "a computed project then a match": [
        {"$project": {"x": 1, "w": {"$add": ["$x", 1]}}},
        {"$match": {"x": {"$lt": 9}}},
    ],
    "a match that passes every row": [
        {"$match": {"x": {"$gte": 0}}},
        {"$project": {"x": 1, "w": {"$add": ["$x", 1]}}},
    ],
    "two matches then a project": [
        {"$match": {"x": {"$lt": 9}}},
        {"$match": {"x": {"$gt": 2}}},
        {"$project": {"x": 1}},
    ],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 50])
@pytest.mark.parametrize("size", [1, 50, 126, 127, 128, 129, 255, 257, 700, 2000])
@pytest.mark.parametrize("label", list(_SBE_ROWS))
def test_a_time_series_match_and_project_the_slot_based_engine_runs_count_their_rows(
    rust_mongo: Any, mongod_rs: Any, label: str, size: int, batch: Any
) -> None:
    """A `$match` and a `$project` over a time-series collection run whole in
    mongod's slot-based engine (`PROJECTION_DEFAULT` over `UNPACK_TS_BUCKET`,
    r8.2.11): no cursor stage and no classic stage, the rows handed over by
    a `block_to_row` whose `getNext` calls `checkForInterruptNoYield` for
    each row and for the call that finds the end, a countdown of 128 of its
    own kept between the batches (`block_to_row.cpp`). This server counted a
    computed `$project` as 6 and none for the `getMore` (mongod 6 and 4), an
    inclusion one as none."""
    pipeline = _SBE_ROWS[label]
    options = {"batchSize": batch} if batch else {}
    setup = _blocking_setup((1, size, 1, True))
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "t", **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "t", **options) == theirs


_META_M1 = {"$match": {"meta": "m1"}}
_ANY_EN = {"collation": {"locale": "en"}}
_META_READS = {
    "a meta match": ([_META_M1], {}),
    "a meta match then an addFields": ([_META_M1, {"$addFields": {"w": 1}}], {}),
    "a match on every meta value": ([{"$match": {"meta": {"$gte": "m0"}}}], {}),
    "a match on every meta value then an addFields": (
        [{"$match": {"meta": {"$gte": "m0"}}}, {"$addFields": {"w": 1}}],
        {},
    ),
    "a meta match under a collation": ([_META_M1], _ANY_EN),
    "a meta match then an addFields under a collation": (
        [_META_M1, {"$addFields": {"w": 1}}],
        _ANY_EN,
    ),
    "a meta match then a sort under a collation": ([_META_M1, {"$sort": {"x": 1}}], _ANY_EN),
    "a hint of the default index": ([{"$addFields": {"w": 1}}], {"hint": {"meta": 1, "ts": 1}}),
    "a natural hint": ([{"$addFields": {"w": 1}}], {"hint": {"$natural": 1}}),
    "a meta and a time bound": (
        [
            {
                "$match": {
                    "meta": "m1",
                    "ts": {"$gte": __import__("datetime").datetime(2026, 1, 1, 2)},
                }
            }
        ],
        {},
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 50])
@pytest.mark.parametrize("size", [1, 50, 300, 1000, 3000])
@pytest.mark.parametrize("label", list(_META_READS))
def test_a_time_series_read_through_one_index_scan_counts_its_planning_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, size: int, batch: Any
) -> None:
    """A filter on the meta field is an `IXSCAN` of the default index over
    the buckets in the classic engine, which the planner builds with one
    check for the scan and one when it is done (`planning_checks`: one more
    than a `COLLSCAN`), then the cursor stage and the unpacking as for any
    read of the buckets; under a collation the index's own collation cannot
    serve a string bound and the buckets are scanned. A plan the trial runs
    several candidates for (the clustered scan among them) has the leaves of
    all of them and is not counted here. This server printed no count (and,
    for a collated meta match, one too few)."""
    pipeline, options = _META_READS[label]
    options = {**options, **({"batchSize": batch} if batch else {})}
    setup = _blocking_setup(("custom", size, 1))
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "t", **options)
    assert theirs and all(c is not None for c in theirs), theirs
    ours = _checks(rust_mongo, False, pipeline, setup, both, "t", **options)
    # A shape this server declines prints no count; it never prints another.
    assert ours == theirs or all(c is None for c in ours), (ours, theirs)


_SBE_GROUPS = {
    "a group that pushes": [{"$group": {"_id": None, "n": {"$sum": 1}, "m": {"$push": "$x"}}}],
    "a group that adds to a set": [{"$group": {"_id": "$x", "m": {"$addToSet": "$s"}}}],
    "a group of first and last": [
        {"$group": {"_id": "$s", "f": {"$first": "$x"}, "l": {"$last": "$x"}}}
    ],
    "a group of a standard deviation": [{"$group": {"_id": "$x", "c": {"$stdDevPop": "$x"}}}],
    "a group on a dotted path": [{"$group": {"_id": "$x.y", "c": {"$sum": 1}}}],
    "a group on an expression": [{"$group": {"_id": {"$mod": ["$x", 3]}, "c": {"$sum": 1}}}],
    "a group on a document": [{"$group": {"_id": {"a": "$x"}, "c": {"$sum": 1}}}],
    "a group summing an expression": [
        {"$group": {"_id": "$x", "c": {"$sum": {"$add": ["$x", 1]}}}}
    ],
    "a group counting": [{"$group": {"_id": "$x", "c": {"$count": {}}}}],
    "a group of an average and a minimum": [
        {"$group": {"_id": "$x", "a": {"$avg": "$x"}, "m": {"$min": "$x"}}}
    ],
    "a group of every time": [{"$group": {"_id": "$ts", "c": {"$sum": 1}}}],
    "a match then a group of every time": [
        {"$match": {"x": {"$lt": 9}}},
        {"$group": {"_id": "$ts", "c": {"$sum": 1}}},
    ],
    "a count behind a match": [{"$match": {"x": {"$lt": 5}}}, {"$count": "c"}],
    "a group then a group": [
        {"$group": {"_id": "$ts", "c": {"$sum": 1}}},
        {"$group": {"_id": "$c", "n": {"$sum": 1}}},
    ],
    "a group then a count": [{"$group": {"_id": "$ts", "c": {"$sum": 1}}}, {"$count": "n"}],
    "a group then a project": [
        {"$group": {"_id": "$ts", "c": {"$sum": 1}}},
        {"$project": {"c": 1}},
    ],
    "a group then an addFields": [
        {"$group": {"_id": "$ts", "c": {"$sum": 1}}},
        {"$addFields": {"w": 1}},
    ],
    "a group then a match": [{"$group": {"_id": "$ts", "c": {"$sum": 1}}}, {"$match": {"c": 1}}],
    "a group then a limit": [{"$group": {"_id": "$ts", "c": {"$sum": 1}}}, {"$limit": 150}],
    "a group then a skip": [{"$group": {"_id": "$ts", "c": {"$sum": 1}}}, {"$skip": 5}],
    "a group then a sort": [
        {"$group": {"_id": "$ts", "c": {"$sum": 1}}},
        {"$sort": {"_id": -1}},
    ],
    "a group then a sort and a limit": [
        {"$group": {"_id": "$ts", "c": {"$sum": 1}}},
        {"$sort": {"_id": -1}},
        {"$limit": 7},
    ],
    "a group a sort and a project": [
        {"$match": {"x": {"$lt": 9}}},
        {"$group": {"_id": "$x", "c": {"$sum": 1}}},
        {"$sort": {"c": 1}},
        {"$project": {"c": 1}},
    ],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 40])
@pytest.mark.parametrize("size", [20, 126, 300, 2000])
@pytest.mark.parametrize("label", list(_SBE_GROUPS))
def test_a_time_series_group_the_slot_based_engine_runs_counts_its_block_to_row_ticks(
    rust_mongo: Any, mongod_rs: Any, label: str, size: int, batch: Any
) -> None:
    """A `$group` the slot-based engine runs over the unpacked buckets is
    built for block processing when every accumulator is a `$sum`, `$min`,
    `$max`, `$avg` or `$count` and the key and their inputs vectorize (a
    dotted path does not): the `block_to_row` that ends the block pipeline
    ticks for each group it hands on and for the call that finds the end;
    any other group reads its input a row at a time behind a `block_to_row`
    that ticks for each row (`SlotBasedStageBuilder::buildGroupImplBlock`,
    r8.2.11). Classic stages behind it (a `$count` is a group and a
    `$project`) read its groups through a cursor stage: the global lock for
    each buffer (32, then twice as many) and a tick for each group and
    stage of the checker of the pipeline. Printed none, or, for a `$group`
    of a `$push`, a count that was not mongod's."""
    pipeline = _SBE_GROUPS[label]
    options = {"batchSize": batch} if batch else {}
    setup = _blocking_setup(("custom", size, 1))
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "t", **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "t", **options) == theirs


_P_X = {"$project": {"x": 1}}
_UNGUARDED = {
    "x ne": {"x": {"$ne": 3}},
    "x exists": {"x": {"$exists": True}},
    "a time bound": {"ts": {"$gte": datetime.datetime(2000, 1, 1)}},
    "x not in": {"x": {"$nin": [1, 2]}},
    "an or of two": {"$or": [{"x": {"$ne": 3}}, {"x": {"$exists": False}}]},
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize(
    "shape", [(5, 100, 1, True), (5, 700, 1, True), (5, 3000, 61, False), (30, 2000, 1, True)]
)
@pytest.mark.parametrize("order", ["match then project", "project then match"])
@pytest.mark.parametrize("pred", list(_UNGUARDED))
def test_a_union_of_an_unguarded_match_and_a_project_uses_a_cursor_stage(
    rust_mongo: Any, mongod_rs: Any, pred: str, order: str, shape: tuple
) -> None:
    """A `$match` with no mixed-schema guard (`$ne`, `$exists`, a bound on
    the time field) leaves the buckets' predicate with no `$expr`, so the
    unpacking is pushed into the slot-based engine with the `$project`, as
    at the top level (explain shows `PROJECTION_DEFAULT` over
    `UNPACK_TS_BUCKET`); but a sub-pipeline is a `Pipeline` over a `$cursor`
    stage always, where the top level hands the executor itself to the
    cursor when the whole pipeline is pushed down. The count is the plan's
    own (a `block_to_row` ticking for each row, its own countdown) read
    through a cursor stage's buffers and ticks (mongod 8.2.11, 2026-12-14:
    10 then 21 over 700 measurements, where the top level counts 6 then 9
    and the classic model 10 then 16). This server declined it."""
    match = {"$match": _UNGUARDED[pred]}
    project = {"$project": {"x": 1, "ts": 1}}
    sub = [match, project] if order == "match then project" else [project, match]
    pipeline = [{"$unionWith": {"coll": "t", "pipeline": sub}}]
    setup = _blocking_setup(shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "c")
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "c") == theirs


_UNION_X = {"$match": {"x": {"$lt": 9}}}
_UNION_PROJECT = {
    "a match and a project": lambda m: [m, _P_X],
    "a project and a match": lambda m: [_P_X, m],
    "a match, a project and a limit": lambda m: [m, _P_X, {"$limit": 5}],
    "a match, a project and a skip": lambda m: [m, _P_X, {"$skip": 5}],
    "a match, a project and an unwind": lambda m: [m, _P_X, {"$unwind": "$x"}],
    "a match, an addFields and a project": lambda m: [m, {"$addFields": {"q": 1}}, _P_X],
    "a match and a computed project": lambda m: [
        m,
        {"$project": {"x": 1, "y": {"$add": ["$x", 1]}}},
    ],
    "a match and an exclusion": lambda m: [m, {"$project": {"s": 0}}],
}
_UNION_GUARDED = {
    "x lt": {"x": {"$lt": 9}},
    "x lte": {"x": {"$lte": 9}},
    "x gt": {"x": {"$gt": 9}},
    "x eq": {"x": 3},
    "x in": {"x": {"$in": [1, 2]}},
    "x range": {"x": {"$gt": 2, "$lt": 9}},
    "x or": {"$or": [{"x": 1}, {"x": 2}]},
    "a string": {"s": {"$gte": "s10"}},
    "the meta field": {"meta": "m1"},
}


_UNION_COMBOS = [("a match and a project", p) for p in _UNION_GUARDED] + [
    (q, "x lt") for q in _UNION_PROJECT if q != "a match and a project"
]


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("shape", [(5, 700, 1, True), (5, 3000, 61, False)])
@pytest.mark.parametrize("pipe,pred", _UNION_COMBOS)
def test_a_union_sub_pipeline_with_a_match_and_a_project_is_run_classic(
    rust_mongo: Any, mongod_rs: Any, pred: str, pipe: str, shape: tuple
) -> None:
    """A `$unionWith` of a time-series collection builds the view's pipeline
    from the pipeline `preparePipelineForExecution` throws for a view, which
    lacks `assumeNoMixedSchemaData`: a comparison on a measurement keeps the
    mixed-schema guard (`$expr` over the types of `control.min` and
    `control.max`) in the buckets' predicate, so the query is not SBE's and a
    `$match` beside an inclusion `$project` is classic stages, as the same
    pipeline over a collection that may hold mixed data is (mongod 8.2.11,
    2026-12-13: `[$project {x: 1}, $match]` 10 and 9 over 700 measurements,
    which the top-level route gave as 8 and 9)."""
    pipeline = [
        {
            "$unionWith": {
                "coll": "t",
                "pipeline": _UNION_PROJECT[pipe]({"$match": _UNION_GUARDED[pred]}),
            }
        }
    ]
    setup = _blocking_setup(shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "c")
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "c") == theirs


_TOP_ONE = {"$top": {"sortBy": {"x": 1}, "output": "$x"}}
_TS_TOP = {
    "top, ascending": ([{"$group": {"_id": "$meta", "t": _TOP_ONE}}], {}),
    "top, descending": (
        [{"$group": {"_id": "$meta", "t": {"$top": {"sortBy": {"x": -1}, "output": "$x"}}}}],
        {},
    ),
    "bottom": (
        [{"$group": {"_id": "$meta", "t": {"$bottom": {"sortBy": {"x": 1}, "output": "$x"}}}}],
        {},
    ),
    "topN": (
        [
            {
                "$group": {
                    "_id": "$meta",
                    "t": {"$topN": {"n": 2, "sortBy": {"x": 1}, "output": "$x"}},
                }
            }
        ],
        {},
    ),
    "bottomN of two fields": (
        [
            {
                "$group": {
                    "_id": "$x",
                    "t": {"$bottomN": {"n": 50, "sortBy": {"ts": -1}, "output": ["$x", "$ts"]}},
                }
            }
        ],
        {},
    ),
    "computed output": (
        [
            {
                "$group": {
                    "_id": "$meta",
                    "t": {"$top": {"sortBy": {"x": 1}, "output": {"$add": ["$x", 1]}}},
                }
            }
        ],
        {},
    ),
    "a dotted output reads rows": (
        [{"$group": {"_id": "$meta", "t": {"$top": {"sortBy": {"x": 1}, "output": "$a.b"}}}}],
        {},
    ),
    "a dotted sort key reads rows": (
        [{"$group": {"_id": "$meta", "t": {"$top": {"sortBy": {"a.b": 1}, "output": "$x"}}}}],
        {},
    ),
    "an object output reads rows": (
        [{"$group": {"_id": "$meta", "t": {"$top": {"sortBy": {"x": 1}, "output": {"a": "$x"}}}}}],
        {},
    ),
    "a sort of two parts, the second the time field": (
        [
            {
                "$group": {
                    "_id": "$meta",
                    "t": {"$top": {"sortBy": {"x": 1, "ts": -1}, "output": "$x"}},
                }
            }
        ],
        {},
    ),
    "a sort of two parts, the time field first": (
        [
            {
                "$group": {
                    "_id": "$meta",
                    "t": {"$top": {"sortBy": {"ts": 1, "x": 1}, "output": "$x"}},
                }
            }
        ],
        {},
    ),
    "a sort of two parts, neither the time field": (
        [
            {
                "$group": {
                    "_id": "$meta",
                    "t": {"$top": {"sortBy": {"x": 1, "meta": -1}, "output": "$x"}},
                }
            }
        ],
        {},
    ),
    "a sort of two parts, the meta field and the time field": (
        [
            {
                "$group": {
                    "_id": "$meta",
                    "t": {"$top": {"sortBy": {"meta": 1, "ts": 1}, "output": "$x"}},
                }
            }
        ],
        {},
    ),
    "a sort of three parts, the time field last": (
        [
            {
                "$group": {
                    "_id": "$meta",
                    "t": {"$top": {"sortBy": {"x": 1, "meta": 1, "ts": 1}, "output": "$x"}},
                }
            }
        ],
        {},
    ),
    "a sort of three parts, the time field first": (
        [
            {
                "$group": {
                    "_id": "$meta",
                    "t": {"$top": {"sortBy": {"ts": 1, "x": 1, "meta": 1}, "output": "$x"}},
                }
            }
        ],
        {},
    ),
    "a bottomN with a sort of two parts, the second the time field": (
        [
            {
                "$group": {
                    "_id": "$x",
                    "t": {"$bottomN": {"n": 3, "sortBy": {"meta": -1, "ts": 1}, "output": "$x"}},
                }
            }
        ],
        {},
    ),
    "beside a sum": (
        [{"$group": {"_id": "$meta", "t": _TOP_ONE, "n": {"$sum": 1}}}],
        {},
    ),
    "beside a push, which has no block builder": (
        [{"$group": {"_id": "$meta", "t": _TOP_ONE, "n": {"$push": "$x"}}}],
        {},
    ),
    "keyed by a field, then a sort": (
        [{"$group": {"_id": "$x", "t": _TOP_ONE}}, {"$sort": {"_id": 1}}],
        {},
    ),
    "keyed by a field, in batches of 3": (
        [{"$group": {"_id": "$x", "t": _TOP_ONE}}],
        {"batchSize": 3},
    ),
    "after a match": (
        [{"$match": {"x": {"$lt": 5}}}, {"$group": {"_id": "$x", "t": _TOP_ONE}}],
        {},
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_TS_TOP))
@pytest.mark.parametrize("shape", [(1, 200, 1, True), (1, 3000, 61, False), (1, 700, 1, True)])
def test_a_time_series_group_of_a_top_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, shape: tuple
) -> None:
    """`$top`, `$bottom`, `$topN` and `$bottomN` have block builders
    (`buildAccumBlockExprsTopBottomN`, r8.2.11): the `$group` is built for
    block processing when the output and the sort key vectorize (an undotted
    sort key is `getSortKeyAsc` of the field's slot), and row by row behind a
    `block_to_row` when they do not (a dotted path, an object literal), the
    two counts apart (5 and 6 over 200 measurements, 8.2.11, 2026-12-13).
    A sort of two parts whose second is the time field is row by row too:
    its parallel-arrays check is `or(not(isArray(first)), true)`, the
    optimizer having folded the date-typed time field's own test to `true`
    but folding `true || x` only, and the vectorizer refuses an `or` of a
    block and a scalar (`buildSortKeys`, `ExpressionConstEval`,
    `Vectorizer::vectorizeLogicalOp`, r8.2.11). This server printed no
    count."""
    pipeline, options = _TS_TOP[label]
    setup = _blocking_setup(shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "t", **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "t", **options) == theirs


_F = {"$addFields": {"q": 1}}
_M_LT = {"$match": {"x": {"$lt": 9}}}
_M_GT = {"$match": {"x": {"$gt": 1}}}
_UNION_COPIES = {
    "a transform then a match": ([{"$unionWith": "t"}, _F, _M_LT], (5, 700, 1, True)),
    "two transforms then a match": ([{"$unionWith": "t"}, _F, _F, _M_LT], (5, 700, 1, True)),
    "a transform and two matches": ([{"$unionWith": "t"}, _F, _M_LT, _M_GT], (5, 700, 1, True)),
    "a match, a transform, a match": (
        [{"$unionWith": "t"}, _M_GT, _F, _M_LT],
        (5, 700, 1, True),
    ),
    "a transform that sets the matched field": (
        [{"$unionWith": "t"}, {"$set": {"x": 3}}, _M_LT],
        (5, 700, 1, True),
    ),
    "a bucket each": ([{"$unionWith": "t"}, _F, _M_LT], (5, 3000, 61, False)),
    "many local documents": ([{"$unionWith": "t"}, _F, _M_LT], (30, 2000, 1, True)),
    "a small union": ([{"$unionWith": "t"}, _F, _F, _M_LT], (5, 100, 1, True)),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_UNION_COPIES))
def test_a_union_whose_copies_are_reordered_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """The stages behind a `$unionWith` are copied to the end of its
    pipeline (`DocumentSourceUnionWith::doOptimizeAt`); a copy of a `$match`
    behind a copy of another stage is moved ahead of it by the sub-pipeline's
    own optimization, so `[$unionWith, $addFields, $match]` counts as
    `[$unionWith, $match, $addFields]` does (mongod 8.2.11, 2026-12-13). This
    server printed no count."""
    pipeline, shape = _UNION_COPIES[label]
    setup = _blocking_setup(shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "c")
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "c") == theirs


def _group_in_a_transaction(
    client: Any, is_mongod: bool, pipeline: list, n: int, reads: int, batch: Any = None
) -> list:
    options = {"batchSize": batch} if batch else {}

    def op(db: Any) -> None:
        with db.client.start_session() as s, s.start_transaction():
            for _ in range(reads):
                list(db.c.aggregate(pipeline, session=s, **options))

    with no_timed_yields(client):
        lines, _ = logged(client, is_mongod, _seed_groups(n), op)
    return [
        a.get("numInterruptChecks")
        for _, a in lines
        if next(iter(a.get("command", {})), "") in ("aggregate", "getMore")
    ]


_GROUP_PROJECT = [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}]
_IN_A_TRANSACTION = {
    "a group and a project": _GROUP_PROJECT,
    "and a set": [*_GROUP_PROJECT, {"$set": {"q": 1}}],
    "a computed key": [{"$group": {"_id": {"$mod": ["$w", 50]}}}, {"$project": {"_id": 1}}],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_IN_A_TRANSACTION))
@pytest.mark.parametrize("n", [3, 31, 33, 97])
@pytest.mark.parametrize("reads", [1, 2])
def test_an_sbe_group_then_project_in_a_transaction_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, n: int, reads: int
) -> None:
    """A transaction's statement holds its global lock to the end, so the
    cursor stage's buffers are no grants and no checks, and the stages' ticks
    are the same as outside one (mongod 8.2.11, 2026-12-13). This server
    printed no count."""
    pipeline = _IN_A_TRANSACTION[label]
    theirs = _group_in_a_transaction(mongod_rs, True, pipeline, n, reads)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _group_in_a_transaction(rust_mongo, False, pipeline, n, reads) == theirs


def _bounded(direction: int, *after: dict, **options: Any) -> tuple:
    return ([{"$sort": {"ts": direction}}, *after], options)


# mongod 8.2.11 (2026-12-13) replaces a `$sort` on the time field alone with
# `$_internalBoundedSort` (`PipelineD::performBoundedSortOptimization`): the
# planner is asked for the buckets in the sort's direction, and the stage
# pulls its source only as far as `BoundedSorter` needs to have a document
# ready (one below the tightest bound a bucket's `control.min` gives; a
# descending sort adds the bucket span to it and has a `$match` on that span
# ahead of the unpacking stage).
_TS_BOUNDED_SORT = {
    "ascending, one bucket": (*_bounded(1), (1, 50, 1, True)),
    "ascending, two buckets": (*_bounded(1), (1, 100, 1, True)),
    "ascending, four buckets": (*_bounded(1), (1, 200, 1, True)),
    "ascending, a bucket each": (*_bounded(1), (1, 200, 61, False)),
    "ascending, 34 buckets": (*_bounded(1), (1, 2000, 1, True)),
    "descending, four buckets": (*_bounded(-1), (1, 200, 1, True)),
    "descending, a bucket each": (*_bounded(-1), (1, 200, 61, False)),
    "descending, 34 buckets": (*_bounded(-1), (1, 2000, 1, True)),
    "ascending, batches of 7": (*_bounded(1, batchSize=7), (1, 200, 1, True)),
    "descending, batches of 120": (*_bounded(-1, batchSize=120), (1, 300, 61, False)),
    "ascending, a disk-use sort": (*_bounded(1, allowDiskUse=True), (1, 200, 1, True)),
    "ascending, a natural hint": (*_bounded(1, hint={"$natural": 1}), (1, 200, 1, True)),
    "ascending, with a limit": (*_bounded(1, {"$limit": 5}), (1, 200, 1, True)),
    "ascending, with a limit past the first batch": (
        *_bounded(1, {"$limit": 150}),
        (1, 200, 1, True),
    ),
    "descending, with a limit": (*_bounded(-1, {"$limit": 120}), (1, 300, 61, False)),
    "ascending, then an addFields": (*_bounded(1, {"$addFields": {"z": 1}}), (1, 200, 1, True)),
    "ascending, a limit then a project": (
        *_bounded(1, {"$limit": 120}, {"$project": {"x": 1}}),
        (1, 200, 1, True),
    ),
    "ascending, then a skip": (*_bounded(1, {"$skip": 3}), (1, 200, 1, True)),
    "descending, then a skip": (*_bounded(-1, {"$skip": 130}), (1, 200, 1, True)),
    "ascending, then a skip and an addFields": (
        *_bounded(1, {"$skip": 3}, {"$addFields": {"q": 1}}, batchSize=9),
        (1, 200, 1, True),
    ),
    "ascending, with a meta field": (*_bounded(1), ("custom", 200, 1)),
    "descending, with a meta field": (*_bounded(-1), ("custom", 200, 1)),
    "ascending, with a meta field and a bucket each": (*_bounded(1), ("custom", 300, 61)),
    "ascending, an index beside it": (*_bounded(1), ("custom", 150, 1, [{"x": 1}])),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_TS_BOUNDED_SORT))
def test_a_time_series_sort_on_the_time_field_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """The bounded sort over the buckets in order, as `BoundedSorter` pulls
    them (`DocumentSourceSort::doGetNext`): a call of the sort for each
    document, and for each document it takes in a call of the unpacking
    stage and, for the first of a bucket, of the cursor stage. This server
    printed no count."""
    pipeline, options, shape = _TS_BOUNDED_SORT[label]
    setup = _blocking_setup(shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "t", **options)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "t", **options) == theirs


_TS_IN_A_TRANSACTION = {
    "an addFields": [{"$addFields": {"z": 1}}],
    "a sort": [{"$sort": {"x": 1}}],
    "no stage": [],
    "a match": [{"$match": {"x": 1}}],
    "a match and a project": [{"$match": {"x": {"$lt": 9}}}, {"$project": {"x": 1}}],
    "a group": [{"$group": {"_id": "$x", "n": {"$sum": 1}}}],
    "a group and a project": [{"$group": {"_id": "$x", "n": {"$sum": 1}}}, {"$project": {"n": 1}}],
    "a count": [{"$count": "n"}],
    "a sort on time": [{"$sort": {"ts": 1}}],
    "a descending sort on time and a limit": [{"$sort": {"ts": -1}}, {"$limit": 5}],
    "a limit": [{"$limit": 7}],
    "an unwind": [{"$addFields": {"a": [1, 2]}}, {"$unwind": "$a"}],
}


def _in_a_transaction(
    client: Any, is_mongod: bool, pipeline: list, shape: tuple, read: str
) -> list:
    """The checks of the aggregates `read` names, one after another in one
    transaction (`t`: the time-series collection, `c`: a plain one)."""

    def op(db: Any) -> None:
        with db.client.start_session() as s, s.start_transaction():
            for name in read.split(","):
                list(db[name].aggregate(pipeline, session=s))

    with no_timed_yields(client):
        lines, _ = logged(client, is_mongod, _blocking_setup(shape), op)
    return [
        a.get("numInterruptChecks")
        for _, a in lines
        if next(iter(a.get("command", {})), "") in ("aggregate", "getMore")
    ]


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize(
    "label,read",
    [
        (label, read)
        for label in _TS_IN_A_TRANSACTION
        for read in ("t", "t,t", "c,t", "t,c")
        if not (label == "a group and a project" and "c" in read)
    ],
)
def test_a_time_series_aggregate_in_a_transaction_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, read: str
) -> None:
    """A transaction's statement holds its global lock to the end, so the
    cursor stage's buffers are no grants; the transaction's first read of
    the view's buckets is a collection lock of its own, a grant and a check
    (mongod 8.2.11, 2026-12-13). This server printed no count."""
    pipeline = _TS_IN_A_TRANSACTION[label]
    for shape in ((1, 50, 1, True), (1, 200, 61, False), (1, 2000, 1, True)):
        theirs = _in_a_transaction(mongod_rs, True, pipeline, shape, read)
        assert theirs and all(c is not None for c in theirs), theirs
        assert _in_a_transaction(rust_mongo, False, pipeline, shape, read) == theirs, shape


_LOOKUP_BLOCKS_BEHIND_ITS_CACHE = {
    "a sort ahead of the variable": ([{"$sort": {"x": 1}}, {"$addFields": {"z": "$$v"}}], (30, 40)),
    "a sort and an addFields ahead of the variable": (
        [{"$addFields": {"w": 1}}, {"$sort": {"x": 1}}, {"$addFields": {"z": "$$v"}}],
        (30, 40),
    ),
    "a sort, an addFields and the variable": (
        [
            {"$addFields": {"w": 1}},
            {"$sort": {"x": 1}},
            {"$set": {"w2": 1}},
            {"$addFields": {"z": "$$v"}},
        ],
        (30, 40),
    ),
    "a match and a sort ahead of the variable": (
        [{"$match": {"y": {"$lt": 2}}}, {"$sort": {"x": 1}}, {"$addFields": {"z": "$$v"}}],
        (30, 40),
    ),
    "sorts ahead of and behind the variable": (
        [
            {"$addFields": {"w": 1}},
            {"$sort": {"x": 1}},
            {"$addFields": {"z": "$$v"}},
            {"$sort": {"y": 1}},
        ],
        (30, 40),
    ),
    "a sort ahead and a group behind": (
        [
            {"$addFields": {"w": 1}},
            {"$sort": {"x": -1}},
            {"$addFields": {"z": "$$v"}},
            {"$group": {"_id": "$z", "n": {"$sum": 1}}},
        ],
        (30, 40),
    ),
    "a sort behind the variable": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}, {"$sort": {"x": 1}}],
        (30, 40),
    ),
    "a group behind the variable": (
        [
            {"$addFields": {"w": 1}},
            {"$addFields": {"z": "$$v"}},
            {"$group": {"_id": "$z", "n": {"$sum": 1}}},
        ],
        (30, 40),
    ),
    "a count behind the variable": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}, {"$count": "n"}],
        (30, 40),
    ),
    "a group, then a sort": (
        [
            {"$addFields": {"w": 1}},
            {"$addFields": {"z": "$$v"}},
            {"$group": {"_id": "$z", "n": {"$sum": 1}}},
            {"$sort": {"n": 1}},
        ],
        (30, 40),
    ),
    "a sort, then a stage": (
        [
            {"$addFields": {"w": 1}},
            {"$addFields": {"z": "$$v"}},
            {"$sort": {"x": 1}},
            {"$addFields": {"w": 1}},
        ],
        (30, 40),
    ),
    "a limit that the source does not fill": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}, {"$limit": 100}],
        (30, 40),
    ),
    "a limit one past the source": (
        [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}, {"$limit": 41}],
        (150, 40),
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("n", [10, 30, 150])
@pytest.mark.parametrize("label", list(_LOOKUP_BLOCKS_BEHIND_ITS_CACHE))
def test_a_pipeline_lookup_whose_stages_block_around_its_cache_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, n: int
) -> None:
    """A `$lookup` whose sub-pipeline has a stage that blocks around the
    cache (mongod 8.2.11, 2026-12-13). The cache stands behind the stages no
    variable reaches: a `$sort` among them is run by the first document and
    its output kept (the same documents), and a `$sort` or a `$group` behind
    the first correlated stage runs over the kept documents for each one
    (`DocumentSourceSequentialDocumentCache::doOptimizeAt`). A `$limit` the
    source does not fill leaves the source to run dry, which freezes the
    cache. This server printed none."""
    stages, (_, m) = _LOOKUP_BLOCKS_BEHIND_ITS_CACHE[label]
    pipeline = [{"$lookup": {"from": "f", "let": _PREFIX_LET, "pipeline": stages, "as": "j"}}]
    setup = _seed_foreign(n, m)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


# A `$limit` behind the first correlated stage that has its count before the
# source runs dry (a limit of 5 over 40 documents; one of 40 too: a limit
# answers end-of-input without asking its source again) never lets the cache
# freeze (`DocumentSourceSequentialDocumentCache::doGetNext` freezes it only
# when its source answers the end), so every local document runs every stage
# again. mongod 8.2.11 (2026-12-13, 2026-12-14): the stages ahead of the cache
# ask the cursor stage for only as many documents as the limit takes (a buffer
# of 32 for each document asked past it, then twice as many: a limit past 32 is
# a second load, a lock grant and a check for each local document), and the
# cache and every stage behind it are asked for each of them, so a run is
# `(stages + 2) * limit + 1 + (stages behind the limit)` calls of one checker:
# 26 for the two stages and a limit of 5, which 101 over 30 local documents
# counts. This server counted the cache's stage once and printed none.
_LOOKUP_UNFROZEN = {
    "a limit of 5": [{"$addFields": {"w": 1}}, {"$addFields": {"z": "$$v"}}, {"$limit": 5}],
    "a limit of the source's size": [
        {"$addFields": {"w": 1}},
        {"$addFields": {"z": "$$v"}},
        {"$limit": 40},
    ],
    "a limit past the first buffer": [
        {"$addFields": {"w": 1}},
        {"$addFields": {"z": "$$v"}},
        {"$limit": 33},
    ],
    "a limit of a buffer": [
        {"$addFields": {"w": 1}},
        {"$addFields": {"z": "$$v"}},
        {"$limit": 32},
    ],
    "two stages ahead of the cache": [
        {"$addFields": {"w": 1}},
        {"$set": {"w2": 2}},
        {"$addFields": {"z": "$$v"}},
        {"$limit": 7},
    ],
    "a stage behind the correlated one": [
        {"$addFields": {"w": 1}},
        {"$addFields": {"z": "$$v"}},
        {"$addFields": {"t": 1}},
        {"$limit": 33},
    ],
    "a project ahead of the cache": [
        {"$project": {"x": 1}},
        {"$addFields": {"z": "$$v"}},
        {"$limit": 40},
    ],
    "stages behind the limit": [
        {"$addFields": {"w": 1}},
        {"$addFields": {"z": "$$v"}},
        {"$limit": 5},
        {"$addFields": {"q": 1}},
        {"$project": {"q": 1}},
    ],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_LOOKUP_UNFROZEN))
@pytest.mark.parametrize("n", [12, 30])
def test_a_pipeline_lookup_whose_cache_never_freezes_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, n: int
) -> None:
    """A `$lookup` whose `$limit` behind the first correlated stage has its
    count before the cached source runs dry (mongod 8.2.11, 2026-12-13). This
    server printed no count for it."""
    pipeline = [
        {
            "$lookup": {
                "from": "f",
                "let": _PREFIX_LET,
                "pipeline": _LOOKUP_UNFROZEN[label],
                "as": "j",
            }
        }
    ]
    setup = _seed_foreign(n, 40)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 10, 101, 1000])
@pytest.mark.parametrize("n", [100, 101, 130, 203, 300])
def test_a_grouped_transaction_that_needs_a_getmore_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, n: int, batch: Any
) -> None:
    """A slot-based `$group` then `$project` inside a transaction whose
    groups fill more than one batch (mongod 8.2.11, 2026-12-14): the first
    batch pulls each group through the cursor stage and the `$project`
    (two ticks of the pipeline's checker) and never meets the end; each
    `getMore` goes on from the ticks the last left, and the one that returns
    the last group pulls once more to find the end. A check falls in every
    128th tick, the cursor stage's buffers take no grant in a transaction,
    and each batch that leaves the cursor open checks it back in
    (`CursorManager::checkInCursor`): 12 then 5 for 101 groups, 12 then 8
    for 300, and for batches of 10 a 6 for each `getMore` and a 7 where a
    tick check falls. The buffers' checks were read as the cause of the 7s
    in the backlog: they are the ticks'. This server printed no count."""
    theirs = _group_in_a_transaction(mongod_rs, True, _GROUP_PROJECT, n, 1, batch)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _group_in_a_transaction(rust_mongo, False, _GROUP_PROJECT, n, 1, batch) == theirs


_GROUPED_OUTSIDE = {
    "a group and a project": _GROUP_PROJECT,
    "and a set": [*_GROUP_PROJECT, {"$set": {"q": 1}}],
    "a computed key": [{"$group": {"_id": {"$mod": ["$w", 150]}}}, {"$project": {"_id": 1}}],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 7, 10, 50, 150])
@pytest.mark.parametrize("n", [101, 130, 223, 224, 300, 700])
@pytest.mark.parametrize("label", list(_GROUPED_OUTSIDE))
def test_a_grouped_getmore_outside_a_transaction_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, n: int, batch: Any
) -> None:
    """The same `$group` then `$project` outside a transaction, whose first
    batch fills (mongod 8.2.11, 2026-12-14: 9 then 2 for 101 groups, 9 then 3
    for 130, 9 then 4 for 223, 9 then 6 for 224, 9 then 7 for 300). The
    `getMore` goes on from the ticks the first left as in a transaction, but
    the cursor stage's buffers are lock grants here
    (`DocumentSourceCursor::loadBatch`): 32 documents, then twice as many,
    loaded as the stages pull them. A buffer that is not filled met the end of
    the executor; one filled exactly (224 = 32 + 64 + 128) does not, and the
    pull that finds the end loads one more, a grant. A first batch loads only
    as many as it pulls and never meets the end; the cursor stays open for
    the `getMore`, whose own count is the ticks it makes, the grants of the
    buffers it loads and the cursor's check-in. This server printed none for
    a cursor left open."""

    def lines(client: Any, is_mongod: bool) -> list:
        def op(db: Any) -> None:
            options = {"batchSize": batch} if batch else {}
            list(db.c.aggregate(_GROUPED_OUTSIDE[label], **options))

        with no_timed_yields(client):
            got, _ = logged(client, is_mongod, _seed_groups(n), op)
        return [
            a.get("numInterruptChecks")
            for _, a in got
            if next(iter(a.get("command", {})), "") in ("aggregate", "getMore")
        ]

    theirs = lines(mongod_rs, True)
    assert theirs and all(c is not None for c in theirs), theirs
    assert lines(rust_mongo, False) == theirs


_UNION_MIXED = {
    "lt and ne": ({"x": {"$lt": 9, "$ne": 3}}, ("mp", "pm")),
    "an and of lt and ne": ({"$and": [{"x": {"$lt": 9}}, {"x": {"$ne": 3}}]}, ("mp", "pm")),
    "lt and a time bound": (
        {"x": {"$lt": 9}, "ts": {"$gte": datetime.datetime(2000, 1, 1)}},
        ("mp", "pm"),
    ),
    "an or of lt and ne": ({"$or": [{"x": {"$lt": 2}}, {"x": {"$ne": 3}}]}, ("mp", "pm")),
    "in and nin": ({"x": {"$in": [1, 2, 5]}, "s": {"$nin": ["a"]}}, ("mp",)),
    "ne and the meta field": ({"x": {"$ne": 3}, "meta": "m1"}, ("mp",)),
    "ne on x and a string bound": ({"x": {"$ne": 3}, "s": {"$gte": "s10"}}, ("mp",)),
}
_UNION_MIXED_CASES = [(p, o) for p, (_, orders) in _UNION_MIXED.items() for o in orders]


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("shape", [(5, 100, 1, True), (5, 700, 1, True), (5, 3000, 61, False)])
@pytest.mark.parametrize("pred,order", _UNION_MIXED_CASES)
def test_a_union_match_that_mixes_guarded_and_unguarded_predicates_counts_its_checks(
    rust_mongo: Any, mongod_rs: Any, pred: str, order: str, shape: tuple
) -> None:
    """Whether the buckets' predicate keeps the mixed-schema guard
    (`createPredicatesOnBucketLevelField`, r8.2.11) decides the plan: an `$and`
    has the predicates of its branches that have one (`$ne`, `$nin` and
    `$exists` have none), so one guarded branch keeps the guard for the whole
    (the classic stages: `x: {$lt: 9, $ne: 3}` counts as `x: {$lt: 9}`), while
    an `$or` has a predicate only if every branch does, so a branch that names
    `$ne` leaves it none and the plan is the slot-based one of an unguarded
    `$match` (mongod 8.2.11, 2026-12-14: 48 shapes measured). Printed none, or a count
    that was not mongod's (`x: {$lt: 9, $ne: 3}` read as unguarded: 11, not 8).
    Not shown, declined: a `$match` behind a `$project` that keeps some of its
    fields (the optimizer splits it), and a guarded one beside `$exists`."""
    match = {"$match": _UNION_MIXED[pred][0]}
    project = {"$project": {"x": 1, "ts": 1}}
    sub = [match, project] if order == "mp" else [project, match]
    pipeline = [{"$unionWith": {"coll": "t", "pipeline": sub}}]
    setup = _blocking_setup(shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "c")
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "c") == theirs


_UNION_SPLIT = {
    "lt and exists": ({"x": {"$lt": 9}, "s": {"$exists": True}}, ("mp", "pm")),
    "lt and exists false": ({"x": {"$lt": 9}, "s": {"$exists": False}}, ("mp", "pm")),
    "an and of lt and exists": (
        {"$and": [{"x": {"$lt": 9}}, {"s": {"$exists": True}}]},
        ("mp", "pm"),
    ),
    "gte and exists on the meta field": (
        {"x": {"$gte": 3}, "meta": {"$exists": True}},
        ("mp", "pm"),
    ),
    "lt, exists and ne": ({"x": {"$lt": 9}, "s": {"$exists": True}, "y": {"$ne": 3}}, ("mp", "pm")),
    "in and nin": ({"x": {"$in": [1, 2, 5]}, "s": {"$nin": ["a"]}}, ("pm",)),
    "ne and the meta field": ({"x": {"$ne": 3}, "meta": "m1"}, ("pm",)),
    "ne on x and a string bound": ({"x": {"$ne": 3}, "s": {"$gte": "s10"}}, ("pm",)),
}
_UNION_SPLIT_CASES = [(p, o) for p, (_, orders) in _UNION_SPLIT.items() for o in orders]


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("shape", [(5, 700, 1, True), (5, 3000, 61, False)])
@pytest.mark.parametrize("pred,order", _UNION_SPLIT_CASES)
def test_a_union_match_the_optimizer_splits_around_a_project_counts_its_checks(
    rust_mongo: Any, mongod_rs: Any, pred: str, order: str, shape: tuple
) -> None:
    """The mixed `$match` shapes of a time-series `$unionWith` this server
    declines (mongod 8.2.11, 2026-12-14): a `$match` behind a `$project` that
    keeps some of the fields it names, which `DocumentSourceMatch::
    splitSourceBy` splits (the part on kept fields moves ahead of the
    `$project`, the rest stays behind it; `ne and the meta field` behind
    `{x: 1, ts: 1}` counts 22 over 700 measurements, 58 over 3000 in 61
    buckets, where the plan of the unsplit `$match` counts 18 and 81), and a
    guarded comparison beside an `$exists` (`x: {$lt: 9}, s: {$exists: true}`
    counts 8, 25 and 13, 50 by the order of the stages and the shape, where
    the same guarded `$match` with a `$ne` counts 8 and 49: the collection has
    no field `s`, so `$ne` passes every measurement and `$exists` none, and
    the sub-pipeline of a union, having lost `assumeNoMixedSchemaData`, has no
    bucket predicate for `$exists`, so it prunes no bucket and every one is
    unpacked). Closed 2026-12-14: the split is `splitMatchExpressionBy`'s,
    the part ahead of the `$project` deciding the plan and the part behind it
    a classic stage after the cursor stage; this server printed none."""
    match = {"$match": _UNION_SPLIT[pred][0]}
    project = {"$project": {"x": 1, "ts": 1}}
    sub = [match, project] if order == "mp" else [project, match]
    pipeline = [{"$unionWith": {"coll": "t", "pipeline": sub}}]
    setup = _blocking_setup(shape)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both, "c")
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both, "c") == theirs


_GROUPED_TAIL = {
    "a skip": [*_GROUP_PROJECT, {"$skip": 5}],
    "a limit": [*_GROUP_PROJECT, {"$limit": 150}],
    "a skip and a limit": [*_GROUP_PROJECT, {"$skip": 5}, {"$limit": 150}],
    "a limit and a skip": [*_GROUP_PROJECT, {"$limit": 150}, {"$skip": 5}],
    "a skip past most of them": [*_GROUP_PROJECT, {"$skip": 120}],
    "a small limit": [*_GROUP_PROJECT, {"$limit": 20}],
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("batch", [None, 50])
@pytest.mark.parametrize("n", [130, 300])
@pytest.mark.parametrize("label", list(_GROUPED_TAIL))
def test_a_grouped_getmore_with_a_skip_or_a_limit_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str, n: int, batch: Any
) -> None:
    """An SBE `$group` and `$project` followed by a `$skip` or a `$limit`,
    whose cursor stays open (mongod 8.2.11, 2026-12-14: 10 then 2 for 130
    groups behind a `$skip`, 10 then 3 behind a `$limit`, 5 for a `$limit` of
    20, 8, 6 then 2 for batches of 50). The stages tick as they pull and the
    cursor stage's buffers are loaded as they are pulled
    (`test_a_grouped_getmore_outside_a_transaction_counts_its_interrupt_checks`)
    but a `$skip` and a `$limit` change what is pulled, and when. Closed
    2026-12-14: the stages are one `TickTail` over the groups, as a `$sort`'s
    are, and the buffers load for the pulls it makes of the cursor stage
    (`GroupLoads`), over the groups the cursor stage holds, not the fewer a
    `$skip` returns. mongod's optimizer moves a `$skip` or `$limit` ahead of
    the `$project` (explain: `[$cursor, $skip, $project]`), which
    `hoist_runnable` already does, so a dropped group costs one tick (the
    cursor stage's) and a returned one three. Swept over 240 more shapes
    (50 to 700 groups, batches of 7, 40, 150, a `$skip` and a `$limit` side
    by side and apart, behind a `$set`, in a transaction) with no
    difference. This server printed none."""

    def lines(client: Any, is_mongod: bool) -> list:
        def op(db: Any) -> None:
            options = {"batchSize": batch} if batch else {}
            list(db.c.aggregate(_GROUPED_TAIL[label], **options))

        with no_timed_yields(client):
            got, _ = logged(client, is_mongod, _seed_groups(n), op)
        return [
            a.get("numInterruptChecks")
            for _, a in got
            if next(iter(a.get("command", {})), "") in ("aggregate", "getMore")
        ]

    theirs = lines(mongod_rs, True)
    assert theirs and all(c is not None for c in theirs), theirs
    assert lines(rust_mongo, False) == theirs


_AZ = {"$addFields": {"z": "$$v"}}
_LOOKUP_CACHE_OPEN = {
    "a skip and a limit behind the correlated stage": (
        12,
        [{"$project": {"x": 1, "y": 1}}, _AZ, {"$skip": 2}, {"$limit": 4}],
    ),
    "a skip ahead of a correlated match and a limit": (
        30,
        [{"$skip": 3}, _PREFIX_EQ, {"$limit": 33}],
    ),
    "a match ahead of the cache and a limit": (
        12,
        [{"$match": {"y": {"$lt": 2}}}, {"$addFields": {"z": {"$add": ["$x", "$$v"]}}}]
        + [{"$limit": 33}],
    ),
    "a limit ahead of the cache and a limit behind": (
        12,
        [{"$limit": 20}, {"$addFields": {"z": {"$add": ["$x", "$$v"]}}}, {"$limit": 5}],
    ),
    "a skip ahead of the cache and a limit": (12, [{"$skip": 3}, _AZ, {"$limit": 33}]),
    "a whole-document replace ahead of the cache": (30, [{"$replaceWith": "$$ROOT"}, _AZ]),
    "a sort, a correlated project, a limit and a skip": (
        12,
        [{"$sort": {"x": 1}}, {"$project": {"z": "$$v", "x": 1}}, {"$limit": 4}, {"$skip": 2}],
    ),
    # The cache freezes only when the stages ahead of it pass fewer
    # documents than the limit behind takes: 27 of the 40 pass the match.
    "a limit one short of what the match ahead passes": (
        12,
        [{"$match": {"y": {"$lt": 2}}}, _AZ, {"$limit": 26}],
    ),
    "a limit of what the match ahead passes": (
        12,
        [{"$match": {"y": {"$lt": 2}}}, _AZ, {"$limit": 27}],
    ),
    "a limit one past what the match ahead passes": (
        12,
        [{"$match": {"y": {"$lt": 2}}}, _AZ, {"$limit": 28}],
    ),
    "a limit behind a correlated match": (30, [_AZ, _PREFIX_EQ, {"$limit": 2}]),
    "a limit and a skip behind a map": (12, [_AZ, {"$limit": 5}, {"$skip": 2}]),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_LOOKUP_CACHE_OPEN))
def test_a_pipeline_lookup_whose_cache_has_stages_that_drop_or_stop_counts_its_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A `$lookup` whose sequential document cache stands behind stages that
    pass on fewer documents than they take (a `$skip`, a `$match`, a `$limit`)
    or whose `$limit` and `$skip` side by side the optimizer folds (mongod
    8.2.11, 2026-12-14, over 40 foreign documents and 12 or 30 local ones: 42,
    19, 16, 42, 65, 28 and 8). Closed 2026-12-14: whether the cache freezes
    follows from how many documents the stages ahead of it pass to the stages
    behind it, which pull as mongod's chain pulls them (`CacheChain`: a
    `getNext` and a tick for each, a `$skip` taking its count on its first
    call and a `$limit` that has its count asking no more), so a `$limit`
    that has its count before the source runs dry leaves the cache building
    and every document runs the whole sub-pipeline again, where one that does
    not freezes it. A `$replaceWith` of `$$ROOT` that opens the pipeline
    stays among the stages ahead of the cache (the optimizer drops it only
    after placing the cache). A `$limit` a `$sort` takes ahead of a
    `$project` lets a `$skip` behind it move ahead too (the hoist goes on
    until nothing moves), which this server stopped short of and counted 9
    where mongod counts 8. A `$skip` that takes every document a `$limit`
    ahead of it passes returns nothing, as mongod's plan does
    (`test_a_pipeline_lookup_whose_skip_takes_what_a_limit_passes_counts_its_checks`)."""
    n, sub = _LOOKUP_CACHE_OPEN[label]
    pipeline = [{"$lookup": {"from": "f", "let": _PREFIX_LET, "pipeline": sub, "as": "j"}}]
    setup = _seed_foreign(n, 40)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs


_LOOKUP_SKIP_PAST = {
    "a limit then a skip of it, behind a map": (3, [_AZ, {"$limit": 5}, {"$skip": 5}]),
    "a limit then a skip past it, behind a map": (12, [_AZ, {"$limit": 5}, {"$skip": 7}]),
    "a limit then a skip past it, ahead of the cache": (
        12,
        [{"$limit": 5}, {"$skip": 5}, _AZ],
    ),
    "a limit, a correlated match and a skip past it": (
        12,
        [_AZ, {"$limit": 5}, _PREFIX_EQ, {"$skip": 6}],
    ),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_LOOKUP_SKIP_PAST))
def test_a_pipeline_lookup_whose_skip_takes_what_a_limit_passes_counts_its_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """A `$skip` that takes every document a `$limit` ahead of it passes
    (mongod 8.2.11, 2026-12-14, over 40 foreign documents and 3 or 12 local
    ones: 14, 41, 8 and 41). mongod's optimizer turns the pair into a plan
    that is a `LIMIT` of 0 over a `SKIP`, which answers end-of-input without
    reading, so the sub-pipeline's source is empty. This server folded the
    pair into its query with a limit of 0, which it reads as no limit: the
    documents behind the skip came back (`tests/mongod_live/
    test_limit_then_skip_results.py`), and the pull chain over them counted
    18, 59, 16 and 59. The query now skips every document in that case."""
    n, sub = _LOOKUP_SKIP_PAST[label]
    pipeline = [{"$lookup": {"from": "f", "let": _PREFIX_LET, "pipeline": sub, "as": "j"}}]
    setup = _seed_foreign(n, 40)
    both = ("aggregate", "getMore")
    theirs = _checks(mongod_rs, True, pipeline, setup, both)
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, setup, both) == theirs
