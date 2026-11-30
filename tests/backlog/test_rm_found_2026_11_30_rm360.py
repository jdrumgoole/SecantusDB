"""Gaps in what a top-k `$sort` counts, found working RM-360 (2026-11-30)."""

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


@pytest.mark.backlog("RM-902")
def test_a_top_k_sort_of_groups_counts_mongods_bytes(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 counts 20,650 bytes for the 50 groups a `$sort` with a
    `$limit` keeps, 413 each; this server 20,618 (2026-11-30). Without the
    `$limit` the two agree."""
    stages = [{"$limit": 50}]
    assert _bytes_sorted(rust_mongo, stages) == _bytes_sorted(mongod, stages)


@pytest.mark.backlog("RM-903")
def test_a_sort_takes_a_limit_through_an_unwind_that_keeps_all(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 copies a `$limit` ahead of an `$unwind` with
    `preserveNullAndEmptyArrays`, and the `$sort` before it takes the copy
    in: it counts 20,650 bytes, this server's whole sort 123,900
    (2026-11-30). Compared loosely enough that the top-k sizing of the test
    above does not decide it."""
    stages = [
        {"$unwind": {"path": "$a", "preserveNullAndEmptyArrays": True}},
        {"$limit": 50},
    ]
    theirs = _bytes_sorted(mongod, stages)
    ours = _bytes_sorted(rust_mongo, stages)
    assert abs(ours - theirs) < theirs / 10, (ours, theirs)


@pytest.mark.backlog("RM-912")
def test_a_sort_goes_ahead_of_an_unwind_behind_a_redact(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 moves a `$sort` ahead of an `$unwind` it reads nothing
    of, behind a `$redact` too: `[..., $redact, $sort, $unwind]`
    (2026-11-30). This server moves it only when no `$redact` is ahead."""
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
