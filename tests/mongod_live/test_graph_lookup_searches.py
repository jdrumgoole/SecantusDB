"""The searches a `$graphLookup` makes of its `from` collection, as
`latencyStats` counts them, against mongod 8.2.11 (RM-961).

mongod walks a depth at a time and queries, in one search, the values of the
frontier its cache does not hold. The cache keeps what a search found, across
input documents, under each `connectToField` value; a value nothing matched is
searched again (measured 2026-12-07).
"""

from __future__ import annotations

from typing import Any

import pytest

CASES = {
    # name: (input documents, `from` documents, extra spec, mongod's searches)
    "unmatched values are searched again": (
        [{"_id": i, "s": 99} for i in range(5)],
        [{"_id": 1}],
        {},
        5,
    ),
    "a found value is cached": ([{"_id": i, "s": 1} for i in range(5)], [{"_id": 1}], {}, 1),
    "a chain is one search a depth": (
        [{"_id": 0, "s": 1}],
        [{"_id": 1, "n": 2}, {"_id": 2, "n": 3}, {"_id": 3, "n": 4}],
        {},
        4,
    ),
    "the cache outlives a document": (
        [{"_id": 0, "s": 1}, {"_id": 1, "s": 1}],
        [{"_id": 1, "n": 2}, {"_id": 2, "n": 3}, {"_id": 3, "n": 4}],
        {},
        5,
    ),
    "a frontier of several values": (
        [{"_id": 0, "s": [1, 5]}],
        [{"_id": 1, "n": [2, 3]}, {"_id": 2}, {"_id": 3}],
        {},
        2,
    ),
    "maxDepth ends the walk": (
        [{"_id": 0, "s": 1}],
        [{"_id": 1, "n": 2}, {"_id": 2, "n": 3}, {"_id": 3, "n": 4}],
        {"maxDepth": 1},
        2,
    ),
    "restrictSearchWithMatch": (
        [{"_id": 0, "s": 1}, {"_id": 1, "s": 1}],
        [{"_id": 1, "n": 2, "k": 1}, {"_id": 2, "n": 3}],
        {"restrictSearchWithMatch": {"k": 1}},
        3,
    ),
    "equal numbers share a cache entry": (
        [{"_id": 0, "s": 1}, {"_id": 1, "s": 1.0}],
        [{"_id": 1}],
        {},
        1,
    ),
    "a cycle": (
        [{"_id": 0, "s": 1}, {"_id": 1, "s": 2}],
        [{"_id": 1, "n": 2}, {"_id": 2, "n": 1}],
        {},
        2,
    ),
    "a string is not a number": ([{"_id": 0, "s": "1"}, {"_id": 1, "s": 1}], [{"_id": 1}], {}, 2),
    "a missing startWith searches null": ([{"_id": 0}], [{"_id": 1}], {}, 1),
    "each missing startWith searches": (
        [{"_id": 0}, {"_id": 1, "s": None}, {"_id": 2}, {"_id": 3, "s": None}],
        [{"_id": None}, {"_id": 1}],
        {},
        3,
    ),
}


def _searches(client: Any, outer: list, foreign: list, extra: dict) -> int:
    client.drop_database("rm961")
    db = client["rm961"]
    db.c.insert_many(outer)
    db.o.insert_many(foreign)
    spec = {
        "from": "o",
        "startWith": "$s",
        "connectFromField": "n",
        "connectToField": "_id",
        "as": "x",
        **extra,
    }
    list(db.c.aggregate([{"$graphLookup": spec}]))
    stats = next(db.o.aggregate([{"$collStats": {"latencyStats": {}}}]))["latencyStats"]
    return stats["reads"]["ops"] - 1  # less the `$collStats`


@pytest.mark.parametrize("name", list(CASES))
def test_graph_lookup_searches(name: str, rust_mongo: Any, mongod_rs: Any) -> None:
    outer, foreign, extra, measured = CASES[name]
    assert _searches(mongod_rs, outer, foreign, extra) == measured
    assert _searches(rust_mongo, outer, foreign, extra) == measured
