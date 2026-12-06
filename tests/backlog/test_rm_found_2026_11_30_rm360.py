"""Gaps in what a top-k `$sort` counts and in what `explain` lists, found
working RM-360 (2026-11-30)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import fresh

_FRONT = [
    {"$addFields": {"q": {"$mod": ["$x", 3]}}},
    {"$group": {"_id": "$x", "a": {"$first": "$a"}, "n": {"$sum": "$q"}}},
    {"$sort": {"n": 1, "_id": 1}},
]


def _bytes_sorted(client: Any, stages: list) -> int:
    """`metrics.query.sort.totalBytesSorted` for a `$sort` of 300 groups."""
    db = client[fresh("topk")]
    db.c.insert_many([{"_id": n, "x": n, "a": list(range(n % 4))} for n in range(300)])

    def total() -> int:
        return int(
            client.admin.command("serverStatus")["metrics"]["query"]["sort"]["totalBytesSorted"]
        )

    before = total()
    list(db.c.aggregate(_FRONT + stages))
    after = total()
    client.drop_database(db.name)
    return after - before


@pytest.mark.backlog_fixed("RM-902")
def test_a_top_k_sort_of_groups_counts_mongods_bytes(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 counts 20,650 bytes for the 50 groups a `$sort` with a
    `$limit` keeps; this server counted 20,618, the bytes of the 50 groups
    it read first (2026-11-30). Without the `$limit` the two agreed."""
    stages = [{"$limit": 50}]
    assert _bytes_sorted(rust_mongo, stages) == _bytes_sorted(mongod, stages)


@pytest.mark.backlog_fixed("RM-902")
@pytest.mark.parametrize("budget", [104_857_600, 50_000])
@pytest.mark.parametrize("way", [1, -1])
def test_a_top_k_sort_counts_the_documents_it_keeps(
    rust_mongo: Any, mongod: Any, way: int, budget: int
) -> None:
    """mongod 8.2.11 counts a document that replaces another in its top-k
    sorter in that one's place, in memory or spilling; this server left the
    replaced one counted, which shows once their sizes differ (2026-12-01:
    167 bytes to 3,147 for a `find` in memory, descending, limit 2)."""
    knob = "internalQueryMaxBlockingSortMemoryUsageBytes"

    def counted(client: Any) -> list[int]:
        db = client[fresh("topkfind")]
        db.c.insert_many([{"_id": i, "k": i, "s": "x" * (20 + 5 * i)} for i in range(300)])
        was = client.admin.command({"getParameter": 1, knob: 1})[knob]
        client.admin.command({"setParameter": 1, knob: budget})

        def total() -> int:
            return int(
                client.admin.command("serverStatus")["metrics"]["query"]["sort"]["totalBytesSorted"]
            )

        out = []
        try:
            for limit in (2, 50, 150):
                before = total()
                list(db.c.find({}, batch_size=1000).sort("k", way).limit(limit))
                out.append(total() - before)
        finally:
            client.admin.command({"setParameter": 1, knob: was})
            client.drop_database(db.name)
        return out

    assert counted(rust_mongo) == counted(mongod)


@pytest.mark.backlog_fixed("RM-1002")
def test_a_sort_of_distinct_scan_groups_counts_mongods_bytes(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 counts 245 bytes for each `{_id, k}` group a
    `$groupByDistinctScan` hands a `$sort`, 213 for `{_id}` alone, 309 with
    a 40-byte string `s` and 341 with `k` and `s`: room for every field is
    reserved. This server counted 245 for `{_id}` too (2026-12-06)."""

    def counted(client: Any) -> list[int]:
        db = client[fresh("distinctsort")]
        db.c.insert_many([{"_id": n, "k": n, "s": "x" * 40} for n in range(50)])

        def total() -> int:
            return int(
                client.admin.command("serverStatus")["metrics"]["query"]["sort"]["totalBytesSorted"]
            )

        out = []
        k = {"k": {"$first": "$k"}}
        s = {"s": {"$first": "$s"}}
        for fields in ({}, k, s, {**k, **s}):
            before = total()
            list(db.c.aggregate([{"$group": {"_id": "$_id", **fields}}, {"$sort": {"_id": 1}}]))
            out.append(total() - before)
        client.drop_database(db.name)
        return out

    assert counted(rust_mongo) == counted(mongod)


@pytest.mark.backlog_fixed("RM-903")
def test_a_sort_takes_a_limit_through_an_unwind_that_keeps_all(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 copies a `$limit` ahead of an `$unwind` with
    `preserveNullAndEmptyArrays`, and the `$sort` before it takes the copy
    in: it counts 20,650 bytes, where this server's whole sort counted
    123,900 (2026-11-30). Compared loosely enough that the top-k sizing of the test
    above does not decide it."""
    stages = [
        {"$unwind": {"path": "$a", "preserveNullAndEmptyArrays": True}},
        {"$limit": 50},
    ]
    theirs = _bytes_sorted(mongod, stages)
    ours = _bytes_sorted(rust_mongo, stages)
    assert abs(ours - theirs) < theirs / 10, (ours, theirs)


@pytest.mark.backlog_fixed("RM-912")
def test_a_sort_goes_ahead_of_an_unwind_behind_a_redact(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 moves a `$sort` ahead of an `$unwind` it reads nothing
    of, behind a `$redact` too: `[..., $redact, $sort, $unwind]`
    (2026-11-30). This server moved it only when no `$redact` was ahead."""
    pipeline = [
        *_FRONT[:2],
        {"$redact": {"$cond": [{"$eq": ["$n", 1]}, "$$PRUNE", "$$KEEP"]}},
        {"$unwind": "$a"},
        {"$sort": {"_id": 1}},
    ]

    def order(client: Any) -> list[str]:
        db = client[fresh("redactsort")]
        db.c.insert_many([{"_id": n, "x": n, "a": [1, 2]} for n in range(3)])
        reply = db.command(
            "explain",
            {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
            verbosity="queryPlanner",
        )
        client.drop_database(db.name)
        return [next(iter(s)) for s in reply["stages"][1:]]

    theirs = order(mongod)
    assert theirs[-2:] == ["$sort", "$unwind"]
    assert order(rust_mongo) == theirs


_UNWIND = {"$unwind": "$a"}
_BY_N = {"$sort": {"n": 1}}
_JOIN = {"$lookup": {"from": "d", "localField": "_id", "foreignField": "_id", "as": "z"}}
_GRAPH = {
    "$graphLookup": {
        "from": "d",
        "startWith": "$x",
        "connectFromField": "x",
        "connectToField": "_id",
        "as": "z",
    }
}


def _names_and_answer(client: Any, pipeline: list) -> tuple[list[str], list]:
    """The stages `explain` lists after its `$cursor`, and what they answer."""
    db = client[fresh("sortahead")]
    db.c.insert_many([{"_id": i, "x": i, "n": i % 2, "a": [1, 2], "b": [3, 4]} for i in range(10)])
    db.d.insert_many([{"_id": i, "n": i % 2, "a": [5]} for i in range(4)])
    reply = db.command(
        "explain",
        {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
        verbosity="queryPlanner",
    )
    sampled = any("$sample" in s for s in pipeline)
    answer = [] if sampled else list(db.c.aggregate(pipeline))
    client.drop_database(db.name)
    return [next(iter(s)) for s in reply["stages"][1:]], answer


@pytest.mark.backlog_fixed("RM-912")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$redact": "$$KEEP"}, _UNWIND, {"$unwind": "$b"}, _BY_N],
        [{"$redact": "$$KEEP"}, {"$limit": 5}, _UNWIND, _BY_N],
        [{"$redact": "$$KEEP"}, _UNWIND, _BY_N, {"$skip": 2}],
        [{"$redact": "$$KEEP"}, _UNWIND, {"$sort": {"a": 1}}],
        [{"$redact": "$$KEEP"}, {"$unwind": {"path": "$a", "includeArrayIndex": "n"}}, _BY_N],
        [{"$sample": {"size": 50}}, _UNWIND, _BY_N],
        [{"$unionWith": "d"}, _UNWIND, _BY_N],
        [{"$facet": {"a": [{"$limit": 3}]}}, _UNWIND, _BY_N],
        [{"$redact": "$$KEEP"}, _JOIN, _UNWIND, _BY_N],
        [{"$redact": "$$KEEP"}, _GRAPH, _UNWIND, _BY_N],
        [_JOIN, {"$unwind": "$z"}, _BY_N],
        [_JOIN, {"$unwind": "$z"}, _UNWIND, _BY_N],
        [{"$redact": "$$KEEP"}, _JOIN, {"$unwind": "$z"}, _BY_N],
    ],
    ids=lambda p: "-".join(next(iter(s))[1:] for s in p),
)
def test_a_sort_goes_ahead_of_an_unwind_wherever_mongod_moves_it(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """mongod 8.2.11 moves the `$sort` behind any stage, which shows in the
    order of what compares equal, and past a `$lookup` or `$graphLookup`,
    but not past an `$unwind` the join absorbed, nor one it reads a field of
    (2026-12-01). This server stopped at the first stage it did not know,
    and moved the `$sort` past an `$unwind` a leading `$lookup` absorbed."""
    assert _names_and_answer(rust_mongo, pipeline) == _names_and_answer(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-1073")
def test_a_match_goes_ahead_of_a_sort_and_an_unwind_behind_any_stage(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists `$sample`, `$match`, `$sort`, `$unwind`; this
    server left the `$match` last (2026-12-01)."""
    pipeline = [{"$sample": {"size": 50}}, _UNWIND, _BY_N, {"$match": {"x": {"$gt": 1}}}]
    ours, _ = _names_and_answer(rust_mongo, pipeline)
    theirs, _ = _names_and_answer(mongod, pipeline)
    assert ours == theirs


@pytest.mark.backlog_fixed("RM-1074")
def test_a_graph_lookup_absorbs_the_unwind_of_its_as(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists the `$graphLookup` alone, with `unwinding`; this
    server listed the `$unwind` behind it (2026-12-01)."""
    pipeline = [{"$redact": "$$KEEP"}, _GRAPH, {"$unwind": "$z"}]
    ours, _ = _names_and_answer(rust_mongo, pipeline)
    theirs, _ = _names_and_answer(mongod, pipeline)
    assert ours == theirs


_ADD = {"$addFields": {"q": {"$mod": ["$x", 3]}}}
_OVER = {"$match": {"q": {"$gt": 0}}}
_UNDER = {"$match": {"q": {"$lt": 2}}}


def _listed(client: Any, pipeline: list, verbosity: str = "queryPlanner") -> list[dict]:
    """The stages `explain` lists after its `$cursor`, without their counters."""
    db = client[fresh("sidebyside")]
    db.c.insert_many([{"_id": n, "x": n} for n in range(9)])
    reply = db.command(
        "explain", {"aggregate": "c", "pipeline": pipeline, "cursor": {}}, verbosity=verbosity
    )
    client.drop_database(db.name)
    return [{k: v for k, v in s.items() if k.startswith("$")} for s in reply["stages"][1:]]


@pytest.mark.backlog_fixed("RM-932")
def test_matches_side_by_side_are_one(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 joins `$match`es side by side left behind another stage
    (2026-11-30: one of `$and: [a, b]` behind an `$addFields`). This server
    joined only those at the front, listed the rest apart, and ticked its
    interrupt checker for each."""
    for after in (
        [],
        [{"$match": {"q": 1}}],
        [{"$match": {}}],
        [{"$match": {"x": 1}}],
        [{"$group": {"_id": "$x"}}],
        [{"$unwind": "$z"}, _OVER, _UNDER],
    ):
        pipeline = [_ADD, _OVER, _UNDER, *after]
        theirs = _listed(mongod, pipeline)
        assert any("$and" in s.get("$match", {}) for s in theirs), theirs
        assert _listed(rust_mongo, pipeline) == theirs, pipeline


@pytest.mark.backlog_fixed("RM-933")
def test_matches_behind_a_redact_are_copied_as_mongod_copies_them(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists `$and: [a, b, a, a, b]` behind the `$addFields`;
    this server listed `[a, b, a]` (2026-11-30), until RM-933 copied each
    run of the `$match`es behind a `$redact` as mongod's passes do."""
    pipeline = [_ADD, _OVER, _UNDER, {"$redact": "$$KEEP"}, _OVER, _UNDER]
    assert _listed(rust_mongo, pipeline) == _listed(mongod, pipeline)


_REDACT = {"$redact": "$$KEEP"}


@pytest.mark.backlog_fixed("RM-933")
@pytest.mark.parametrize(
    "pipeline",
    [
        [_ADD, _REDACT, _OVER],
        [_ADD, _OVER, _REDACT, _OVER],
        [_ADD, _REDACT, _OVER, _UNDER],
        [_REDACT, _OVER],
        [_OVER, _REDACT, _UNDER],
        [_ADD, _REDACT, _OVER, _REDACT, _UNDER],
        [_ADD, _OVER, _REDACT, _REDACT, _UNDER],
    ],
    ids=["ARa", "AaRa", "ARab", "Ra", "aRb", "ARaRb", "AaRRb"],
)
def test_redact_copies_in_each_shape(rust_mongo: Any, mongod: Any, pipeline: list) -> None:
    """The shapes probed on mongod 8.2.11 fixing RM-933: a `$redact` with k
    `$match`es behind it gets k copies a pass, and a joined `$and` is flat."""
    assert _listed(rust_mongo, pipeline) == _listed(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-933")
def test_a_facets_matches_side_by_side_are_one(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 joins the `$match`es of a `$facet`'s own pipeline; this
    server listed each (2026-11-30), until RM-1005 ran the sub-pipeline
    through the pipeline's own reordering."""

    def matches(client: Any) -> list[dict]:
        (facet,) = _listed(client, [{"$facet": {"a": [_ADD, _OVER, _UNDER]}}], "executionStats")
        return [s["$match"] for s in facet["$facet"]["a"] if "$match" in s]

    assert matches(rust_mongo) == matches(mongod)
