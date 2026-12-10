"""Tests for RM-1101: aggregates whose line prints no `numInterruptChecks`
where mongod 8.2.11 (a one-member replica set, macOS arm64, time-based yields
off) prints one. Open: `$lookup` (4 over twelve documents, `seed`), which
mongod's slot-based engine runs (see the item). Fixed, 2026-12-10: `$sample`
(through the random cursor or a top-k sorter), `$facet` (its tee buffer) and
`$unionWith` (a sub-pipeline with a checker of its own).

An SBE `$group` with stages after it that pass on one document for each
counted mongod's checks since 2026-12-10, its first batch returning every
group (`test_an_sbe_group_then_project_counts_its_interrupt_checks`)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import logged, no_timed_yields, seed

_SHAPES = {
    "$lookup": [{"$lookup": {"from": "c", "localField": "x", "foreignField": "x", "as": "j"}}],
}


def _checks(client: Any, is_mongod: bool, pipeline: list, setup: Any = seed) -> list:
    with no_timed_yields(client):
        lines, _ = logged(client, is_mongod, setup, lambda d: list(d.c.aggregate(pipeline)))
    return [
        a.get("numInterruptChecks")
        for _, a in lines
        if next(iter(a.get("command", {})), "") == "aggregate"
    ]


@pytest.mark.backlog("RM-1101")
@pytest.mark.parametrize("label", list(_SHAPES))
def test_an_aggregate_line_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    theirs = _checks(mongod_rs, True, _SHAPES[label])
    assert theirs and all(n is not None for n in theirs), theirs
    assert _checks(rust_mongo, False, _SHAPES[label]) == theirs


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
