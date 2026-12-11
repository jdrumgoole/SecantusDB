"""Tests for RM-1101: aggregates whose line prints no `numInterruptChecks`
where mongod 8.2.11 (a one-member replica set, macOS arm64, time-based yields
off) prints one. Fixed, 2026-12-11: a `$lookup` on `localField` /
`foreignField` that is the whole pipeline (mongod's slot-based engine runs it:
the calls of its plan's `coscan` and `unwind` stages, one check in 128 of
each), and one with a find layer in front or classic stages behind it. Open:
the `$lookup` with a `pipeline`, and one with an `$unwind` after it.
Fixed, 2026-12-10: `$sample`
(through the random cursor or a top-k sorter), `$facet` (its tee buffer) and
`$unionWith` (a sub-pipeline with a checker of its own).

An SBE `$group` with stages after it that pass on one document for each
counted mongod's checks since 2026-12-10, its first batch returning every
group (`test_an_sbe_group_then_project_counts_its_interrupt_checks`)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import logged, no_timed_yields, seed


def _checks(
    client: Any,
    is_mongod: bool,
    pipeline: list,
    setup: Any = seed,
    commands: tuple[str, ...] = ("aggregate",),
    **options: Any,
) -> list:
    with no_timed_yields(client):
        lines, _ = logged(
            client, is_mongod, setup, lambda d: list(d.c.aggregate(pipeline, **options))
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


@pytest.mark.backlog("RM-1101")
def test_a_pipeline_lookup_counts_its_interrupt_checks(rust_mongo: Any, mongod_rs: Any) -> None:
    """A `$lookup` with a `pipeline` runs in the classic engine, a
    sub-pipeline for each local document (8 over twelve documents on mongod
    8.2.11, 2026-12-11; the Rust server prints none)."""
    pipeline = [{"$lookup": {"from": "c", "pipeline": [{"$match": {"y": 1}}], "as": "j"}}]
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
