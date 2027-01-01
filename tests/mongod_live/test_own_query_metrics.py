"""``includeQueryStatsMetrics: true`` gives a command what it counted itself,
compared with mongod (measured 8.2.11, 2027-01-01): where the ``metrics`` are
in the reply, their types, what was examined and how it was planned. Times,
bytes read and the processor time depend on the machine, so only their types
are compared."""

from __future__ import annotations

import datetime
from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_command_options import _raw

MEASURED = {
    "bytesRead",
    "readingTimeMicros",
    "workingTimeMillis",
    "cpuNanos",
    "delinquentAcquisitions",
    "totalAcquisitionDelinquencyMillis",
    "maxAcquisitionDelinquencyMillis",
}
START = datetime.datetime(2026, 1, 1)


def _aggregate(*stages: dict[str, Any], **options: Any) -> dict[str, Any]:
    return {"aggregate": "c", "pipeline": list(stages), "cursor": {}, **options}


# Those whose checks for an interrupt are all counted.
CHECKED: list[dict[str, Any]] = [
    {"find": "c"},
    {"find": "c", "filter": {"a": 1}},
    {"find": "c", "filter": {"_id": 3}},
    {"find": "c", "sort": {"s": 1}, "limit": 3},
    {"find": "c", "batchSize": 0},
    {"find": "c", "batchSize": 2},
    {"find": "c", "batchSize": 2, "singleBatch": True},
    {"find": "c", "filter": {"a": {"$gte": 0}}, "projection": {"_id": 0, "a": 1}},
    {"find": "missing"},
    {"count": "c"},
    {"count": "c", "query": {"a": 1}},
    {"count": "missing"},
    {"distinct": "c", "key": "a"},
    {"distinct": "c", "key": "s"},
    {"distinct": "missing", "key": "a"},
]
UNCHECKED: list[dict[str, Any]] = [
    # Planned by trial twice, then from the plan cache.
    *[{"find": "c", "filter": {"a": 1, "b": {"$gt": 3}}} for _ in range(3)],
    _aggregate({"$group": {"_id": "$a"}}),
    _aggregate({"$sort": {"s": 1}}),
    _aggregate({"$unionWith": "c"}),
    _aggregate({"$facet": {"a": [{"$match": {"a": 1}}]}}),
    _aggregate({"$collStats": {"count": {}}}),
    _aggregate({"$merge": "out"}),
    _aggregate(explain=True),
    {"explain": {"find": "c", "includeQueryStatsMetrics": True}, "verbosity": "queryPlanner"},
    {"aggregate": 1, "pipeline": [{"$documents": [{"a": 1}]}], "cursor": {}},
    {"find": "v"},
    {"find": "ts"},
    {"count": "v"},
    {"count": "ts"},
    {"distinct": "v", "key": "b"},
    {"distinct": "ts", "key": "x"},
    {"distinct": "ts", "key": "x", "query": {"m": 1}},
    {"find": "c", "sort": {"a": 7}},
]


def _fill(client: Any) -> None:
    client.drop_database("opts")
    db = client.opts
    db.c.insert_many([{"_id": i, "a": i % 5, "b": i, "s": "x" * 50} for i in range(20)])
    db.c.create_index("a")
    db.c.create_index("b")
    db.command("create", "v", viewOn="c", pipeline=[{"$match": {"a": 1}}])
    db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
    minute = datetime.timedelta(minutes=1)
    db.ts.insert_many([{"t": START + i * minute, "m": 1, "x": i, "_id": i} for i in range(5)])


def _shown(reply: Any, checked: bool) -> Any:
    """The metrics and where they are: the keys of the reply, or its error."""
    if isinstance(reply, list):
        return reply
    holder = reply.get("cursor", reply)
    metrics = holder.get("metrics")
    if metrics is None:
        return "none"
    found = {
        k: type(v).__name__
        if k in MEASURED or (k == "numInterruptChecks" and not checked)
        else (type(v).__name__, v)
        for k, v in metrics.items()
    }
    return [list(holder), list(found.items())]


@pytest.mark.parametrize("checked", [True, False], ids=["reads", "others"])
def test_a_command_is_given_what_it_counted(rust_mongo: Any, mongod: Any, checked: bool) -> None:
    def run(client: Any) -> list[Any]:
        _fill(client)
        out = []
        try:
            with _raw(client) as send:
                for command in CHECKED if checked else UNCHECKED:
                    for asked in (True, False):
                        if "explain" in command and not asked:
                            continue
                        option = {} if "explain" in command else {"includeQueryStatsMetrics": asked}
                        reply = send({**command, **option})
                        out.append((repr(command), asked, _shown(reply, checked)))
        finally:
            client.drop_database("opts")
        return out

    same(run(rust_mongo), run(mongod))


@pytest.mark.parametrize(
    "command",
    [
        {"find": "c", "batchSize": 4},
        {"find": "c", "batchSize": 4, "sort": {"s": 1}},
        {"find": "c", "batchSize": 4, "filter": {"a": {"$gte": 0}}},
        _aggregate({"$group": {"_id": "$b"}}, cursor={"batchSize": 4}),
    ],
    ids=["scan", "sort", "index", "group"],
)
def test_a_get_more_asks_for_its_own(rust_mongo: Any, mongod: Any, command: dict[str, Any]) -> None:
    """Whether or not the command that opened the cursor asked."""

    def run(client: Any) -> list[Any]:
        _fill(client)
        out = []
        try:
            with _raw(client) as send:
                for first in (True, False):
                    for later in (True, False):
                        reply = send({**command, "includeQueryStatsMetrics": first})
                        cursor = reply["cursor"]["id"]
                        for size in (3, 100):
                            reply = send(
                                {
                                    "getMore": cursor,
                                    "collection": "c",
                                    "batchSize": size,
                                    "includeQueryStatsMetrics": later,
                                }
                            )
                            out.append((first, later, size, _shown(reply, "find" in command)))
        finally:
            client.drop_database("opts")
        return out

    same(run(rust_mongo), run(mongod))


def test_the_values_of_a_time_series(rust_mongo: Any, mongod: Any) -> None:
    """A ``distinct`` of a time series runs as the aggregation it is on mongod,
    whose values come in no order."""
    queries: list[dict[str, Any]] = [
        {},
        {"m.s": 1},
        {"x": {"$gt": 1}},
        {"t": {"$lt": START + datetime.timedelta(hours=3)}},
        {"$expr": {"$eq": ["$x", 1]}},
        {"x": {"$zz": 1}},
    ]
    options: list[dict[str, Any]] = [
        {},
        {"hint": "x_1"},
        {"hint": "none"},
        {"hint": {"$natural": 1}},
        {"collation": {"locale": "en", "strength": 1}},
    ]

    def run(client: Any) -> list[Any]:
        client.drop_database("opts")
        db = client.opts
        db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
        step = datetime.timedelta(minutes=13)
        db.ts.insert_many(
            [
                {
                    "t": START + i * step,
                    "m": {"s": i % 3, "z": [1, i % 2]},
                    "x": i % 4,
                    "y": [i % 2, "b"],
                    "_id": i,
                }
                for i in range(40)
            ]
        )
        db.ts.create_index("x")
        out = []
        try:
            with _raw(client) as send:
                for key in ("t", "m", "m.z", "m.z.0", "x", "y", "_id", "none"):
                    for query in queries:
                        for option in options:
                            reply = send({"distinct": "ts", "key": key, "query": query, **option})
                            if isinstance(reply, dict):
                                reply = sorted(map(repr, reply["values"]))
                            out.append((key, repr(query), repr(option), reply))
        finally:
            client.drop_database("opts")
        return out

    same(run(rust_mongo), run(mongod))
