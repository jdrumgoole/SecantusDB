"""A `$limit` copied ahead of an `$unwind` that keeps every document, and the
gaps found beside it, working RM-903 (2026-12-02)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import fresh

_FRONT = [
    {"$addFields": {"q": {"$mod": ["$x", 3]}}},
    {"$group": {"_id": "$x", "a": {"$first": "$a"}, "n": {"$sum": "$q"}}},
]
_SORT = {"$sort": {"n": 1, "_id": 1}}


def _keeps(path: str) -> dict:
    return {"$unwind": {"path": path, "preserveNullAndEmptyArrays": True}}


def _limit(n: int) -> dict:
    return {"$limit": n}


def _sorted_and_listed(client: Any, pipeline: list) -> tuple[int, list]:
    """`totalBytesSorted` for `pipeline` over 300 documents, and the stages
    its `explain` lists after the `$cursor`."""
    db = client[fresh("rm903")]
    db.c.insert_many([{"_id": n, "x": n, "a": list(range(n % 4))} for n in range(300)])

    def total() -> int:
        return int(
            client.admin.command("serverStatus")["metrics"]["query"]["sort"]["totalBytesSorted"]
        )

    before = total()
    list(db.c.aggregate(pipeline))
    counted = total() - before
    reply = db.command(
        "explain",
        {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
        verbosity="queryPlanner",
    )
    client.drop_database(db.name)
    return counted, [s for s in reply.get("stages", []) if "$cursor" not in s]


@pytest.mark.backlog_fixed("RM-903")
@pytest.mark.parametrize(
    "tail",
    [
        [_SORT, _keeps("$a"), _keeps("$b"), _limit(50)],
        [_SORT, _keeps("$a"), _limit(50), _keeps("$b"), _limit(20)],
        [_SORT, _keeps("$a"), _limit(50), _limit(20)],
        [_SORT, {"$skip": 7}, _keeps("$a"), _limit(50)],
        [_SORT, {"$skip": 7}, _limit(80), _keeps("$a"), _limit(50)],
        [_SORT, _limit(80), _keeps("$a"), _limit(50)],
        [_SORT, {"$addFields": {"z": 1}}, _keeps("$a"), _limit(50)],
        [_SORT, _keeps("$a"), {"$skip": 3}, _keeps("$b"), _limit(50)],
        [_SORT, _keeps("$a"), {"$addFields": {"z": 1}}, _limit(50)],
        [_keeps("$a"), _limit(50)],
    ],
    ids=[
        "two-unwinds",
        "smaller-behind",
        "limits-merge",
        "skip-ahead",
        "skip-and-limit-ahead",
        "larger-ahead",
        "transform-ahead",
        "skip-between",
        "transform-between",
        "no-sort",
    ],
)
def test_a_limit_is_copied_ahead_of_an_unwind_that_keeps_all(
    rust_mongo: Any, mongod: Any, tail: list
) -> None:
    """mongod 8.2.11 copies a `$limit` right behind an `$unwind` with
    `preserveNullAndEmptyArrays` ahead of it, from behind a second such
    `$unwind` too, merges `$limit`s side by side, and a `$sort` ahead takes
    the copy: `[$sort, $unwind, $unwind, {$limit: 50}]` lists `limit: 50` on
    the sort and a `$limit: 50` behind each `$unwind`, 20,650 bytes sorted
    (2026-12-02). This server sorted all 300 groups, 123,900 bytes."""
    assert _sorted_and_listed(rust_mongo, _FRONT + tail) == _sorted_and_listed(
        mongod, _FRONT + tail
    )


@pytest.mark.backlog_fixed("RM-1079")
def test_a_limit_is_copied_ahead_of_an_unwind_behind_a_smaller_one(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 copies the `$limit: 50` ahead of the `$unwind` in
    `[$group, {$limit: 20}, $addFields, $unwind, {$limit: 50}]` although
    the `$limit: 20` already lets fewer through: it lists `[{$limit: 20},
    $addFields, {$limit: 50}, $unwind, {$limit: 50}]` (2026-12-02). This
    server listed no copy until it matched only its own copy ahead."""
    tail = [_limit(20), {"$addFields": {"z": 1}}, _keeps("$a"), _limit(50)]
    assert _sorted_and_listed(rust_mongo, _FRONT + tail) == _sorted_and_listed(
        mongod, _FRONT + tail
    )


@pytest.mark.backlog_fixed("RM-1079")
@pytest.mark.parametrize("ahead", [[{"$addFields": {"z": 1}}], []], ids=["transform", "none"])
def test_a_limit_the_query_takes_ahead_of_an_unwind_is_listed_as_mongod(
    rust_mongo: Any, mongod: Any, ahead: list
) -> None:
    """Over a collection, mongod 8.2.11 lists `[{$limit: 20}, $addFields,
    $unwind, {$limit: 50}]` as `[$cursor, $addFields, $unwind, {$limit:
    50}]` (2026-12-07): the copy the `$unwind` pushed merges into the query's
    `$limit: 20`, and the `$unwind` does not push it again. Copying it on
    every pass hung this server's `explain` while it was being fixed (RM-1079)."""
    pipeline = [_limit(20), *ahead, _keeps("$a"), _limit(50)]
    assert _sorted_and_listed(rust_mongo, pipeline) == _sorted_and_listed(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-1080")
def test_a_facets_sort_after_a_group_counts_mongods_bytes(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 counts 20,650 bytes for the top 50 of 300 groups that a
    `$sort` inside a `$facet` after a `$group` keeps, as it does with no
    `$facet`; this server counted 11,175 (2026-12-02), sizing each group as a
    document read from the store, until a facet's sub-pipeline ran behind the
    stages ahead of the `$facet` (RM-1080)."""
    pipeline = [*_FRONT, {"$facet": {"f": [_SORT, _limit(50)]}}]
    ours, _ = _sorted_and_listed(rust_mongo, pipeline)
    theirs, _ = _sorted_and_listed(mongod, pipeline)
    assert ours == theirs


@pytest.mark.backlog_fixed("RM-1080")
def test_a_facets_sort_after_a_group_and_a_match_counts_mongods_bytes(
    rust_mongo: Any, mongod: Any
) -> None:
    """A `$match` between the `$group` and the `$facet` hands the groups on as
    the `$group` built them: mongod 8.2.11 counts what it does with no
    `$facet` (2026-12-06)."""
    pipeline = [*_FRONT, {"$match": {"n": {"$gte": 0}}}, {"$facet": {"f": [_SORT, _limit(50)]}}]
    ours, _ = _sorted_and_listed(rust_mongo, pipeline)
    theirs, _ = _sorted_and_listed(mongod, pipeline)
    assert ours == theirs


_TOP = [{"$sort": {"x": -1}}, _limit(30)]
_NONE = [{"$match": {}}]


@pytest.mark.backlog_fixed("RM-1086")
@pytest.mark.parametrize(
    "facets",
    [
        {"f": _TOP, "h": _TOP},
        {"f": _TOP, "h": _TOP, "g": _TOP},
        {"f": _NONE, "h": _TOP},
        {"f": _TOP, "h": _NONE},
        {"z": _NONE, "b": _TOP},
        {"f": _TOP},
        {"f": _NONE, "h": [{"$sort": {"x": -1}}]},
    ],
    ids=["two", "three", "last-only", "first-only", "last-as-written", "one", "unlimited"],
)
def test_a_facet_with_two_sorting_facets_counts_mongods_bytes(
    rust_mongo: Any, mongod: Any, facets: dict
) -> None:
    """mongod 8.2.11 counts the sorts of a `$facet`'s last facet, as written,
    twice when it has two or more facets; this server counted each once
    (2026-12-06)."""
    pipeline = [{"$facet": facets}]
    ours, _ = _sorted_and_listed(rust_mongo, pipeline)
    theirs, _ = _sorted_and_listed(mongod, pipeline)
    assert ours == theirs
