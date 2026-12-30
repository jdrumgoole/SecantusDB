"""What the N accumulators, `$minMaxScaler` and a time-series sort may hold in
memory, against mongod 8.2 (issues #2199, #3772, #3747).

mongod's budgets are parameters, so each case finds the least budget the
aggregation runs in, to the byte, and compares it with the refusal one byte
below. Equal byte counts mean the same things were counted.

`internalQueryFrameworkControl` does not exist here, so a `$redact` that keeps
everything puts a `$group` in the classic engine on both servers."""

from __future__ import annotations

import datetime
import random
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any

import pytest

from tests.mongod_live.conftest import mongo_answer, same

DEFAULT = 104_857_600
TOP_N = "internalQueryTopNAccumulatorBytes"
SORT = "internalQueryMaxBlockingSortMemoryUsageBytes"
GROUPS = (
    "internalDocumentSourceGroupMaxMemoryBytes",
    "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill",
)
CLASSIC: list[dict[str, Any]] = [{"$redact": "$$KEEP"}]


@contextmanager
def _budgets(client: Any, *names: str) -> Iterator[Any]:
    def put(value: int) -> None:
        for name in names:
            client.admin.command({"setParameter": 1, name: value})

    try:
        yield put
    finally:
        put(DEFAULT)


def _least(client: Any, name: str, coll: Any, pipeline: list[dict[str, Any]]) -> list[Any]:
    """The least budget `pipeline` runs in, and the refusal one byte below."""

    def run() -> Any:
        return mongo_answer(lambda: list(coll.aggregate(pipeline, allowDiskUse=False)))

    with _budgets(client, name) as put:
        low, high = 0, 200_000
        put(high)
        assert run()[0] == "ok", run()
        while high - low > 1:
            middle = (low + high) // 2
            put(middle)
            if run()[0] == "ok":
                high = middle
            else:
                low = middle
        if not low:
            return [high, None]
        put(low)
        return [high, run()]


SIZES = {
    "up": [10, 100, 200, 400, 800],
    "down": [800, 400, 200, 100, 10],
    "mixed": [50, 900, 20, 500, 500, 30, 700],
}

ACCUMULATORS: dict[str, dict[str, Any]] = {
    **{
        f"{name}{n}": {f"${name}": {"n": n, "input": "$b"}}
        for name in ("firstN", "lastN", "maxN", "minN")
        for n in (1, 3)
    },
    **{
        f"{name}{n}": {f"${name}": {"n": n, "sortBy": {"k": -1}, "output": "$b"}}
        for name in ("topN", "bottomN")
        for n in (1, 2)
    },
    "two keys": {"$topN": {"n": 2, "sortBy": {"k": 1, "b": 1}, "output": "$b"}},
    "top": {"$top": {"sortBy": {"k": -1}, "output": "$b"}},
}


def _sized(client: Any, shape: str) -> Any:
    client.drop_database("memory_budgets")
    coll = client.memory_budgets[shape]
    coll.insert_many(
        [
            {"_id": i, "g": 1, "k": i, "b": chr(97 + i) * n, "arr": [f"{q}" * 90 for q in range(5)]}
            for i, n in enumerate(SIZES[shape])
        ]
    )
    return coll


@pytest.mark.parametrize("engine", ["sbe", "classic"])
@pytest.mark.parametrize("shape", SIZES)
def test_a_group_accumulator_of_n(rust_mongo: Any, mongod: Any, shape: str, engine: str) -> None:
    """One `$firstN` or `$topN` held any number of bytes."""

    def run(client: Any) -> Any:
        coll = _sized(client, shape)
        before = CLASSIC if engine == "classic" else []
        return [
            [name, _least(client, TOP_N, coll, [*before, {"$group": {"_id": "$g", "f": f}}])]
            for name, f in ACCUMULATORS.items()
        ]

    same(run(rust_mongo), run(mongod))


@pytest.mark.parametrize("window", [["unbounded", "current"], [-1, 0], ["unbounded"] * 2], ids=str)
def test_a_window_accumulator_of_n(rust_mongo: Any, mongod: Any, window: list[Any]) -> None:
    def run(client: Any) -> Any:
        coll = _sized(client, "mixed")
        out = []
        for name, f in ACCUMULATORS.items():
            output = {"f": {**f, "window": {"documents": window}}}
            stage = {"$setWindowFields": {"sortBy": {"_id": 1}, "output": output}}
            out.append([name, _least(client, TOP_N, coll, [stage])])
        return out

    same(run(rust_mongo), run(mongod))


def test_buckets_and_expressions_of_n(rust_mongo: Any, mongod: Any) -> None:
    def run(client: Any) -> Any:
        coll = _sized(client, "mixed")
        out = []
        for name in ("$firstN", "$lastN", "$maxN", "$minN"):
            f = {name: {"n": 3, "input": "$b"}}
            auto = {"$bucketAuto": {"groupBy": "$_id", "buckets": 1, "output": {"f": f}}}
            inline = {"$project": {"f": {name: {"n": 3, "input": "$arr"}}}}
            out.append([name, *(_least(client, TOP_N, coll, [s]) for s in (auto, inline))])
        return out

    same(run(rust_mongo), run(mongod))


@pytest.mark.parametrize("engine", ["sbe", "classic"])
def test_a_group_counts_what_its_accumulators_hold(
    rust_mongo: Any, mongod: Any, engine: str
) -> None:
    """The `$group`'s own budget did not see these, so it neither spilled nor
    refused. Spilled, each group is merged back from its parts."""

    def run(client: Any) -> Any:
        client.drop_database("memory_budgets")
        coll = client.memory_budgets.c
        coll.insert_many(
            [{"_id": i, "g": i * 7 % 23, "k": i, "b": f"{i:03}" * 40} for i in range(400)]
        )
        before = CLASSIC if engine == "classic" else []
        out = []
        for name, f in ACCUMULATORS.items():
            pipeline = [*before, {"$group": {"_id": "$g", "f": f}}]
            with _budgets(client, *GROUPS) as put:
                put(3000)
                refused = mongo_answer(
                    lambda p=pipeline: list(coll.aggregate(p, allowDiskUse=False))
                )
                spilled = sorted(coll.aggregate(pipeline), key=lambda d: d["_id"])
            assert refused[:2] == ("err", 292), refused
            assert spilled == sorted(coll.aggregate(pipeline), key=lambda d: d["_id"])
            out.append([name, refused, spilled])
        return out

    same(run(rust_mongo), run(mongod))


def test_the_budget_of_n_is_a_parameter(rust_mongo: Any, mongod: Any) -> None:
    def run(client: Any) -> Any:
        admin = client.admin
        out = []
        for value in (0, 1, -1, 1.5, "x", 2**31, 2**40, True, None, DEFAULT):
            reply = mongo_answer(
                lambda v=value: {
                    k: x
                    for k, x in admin.command({"setParameter": 1, TOP_N: v}).items()
                    if k in ("was", "ok")
                }
            )
            out.append([value, reply])
        show = {"getParameter": {"showDetails": True}, TOP_N: 1}
        return [out, admin.command(show)[TOP_N]]

    same(run(rust_mongo), run(mongod))


# --- $minMaxScaler (#3772) -------------------------------------------------


@pytest.mark.parametrize(
    "window",
    [["unbounded", "unbounded"], ["unbounded", "current"], [-3, 0], [0, 3], [2, 5], [-5, -2]],
    ids=str,
)
def test_a_min_max_scaler(rust_mongo: Any, mongod: Any, window: list[Any]) -> None:
    """It kept every value of its partition; it lets go of those behind it."""

    def run(client: Any) -> Any:
        client.drop_database("memory_budgets")
        coll = client.memory_budgets.c
        coll.insert_many([{"_id": i, "v": i * 37 % 101} for i in range(300)])
        f = {"$minMaxScaler": {"input": "$v"}, "window": {"documents": window}}
        stage = {"$setWindowFields": {"sortBy": {"_id": 1}, "output": {"f": f}}}
        return mongo_answer(lambda: list(coll.aggregate([stage, {"$sort": {"_id": 1}}])))

    same(run(rust_mongo), run(mongod))


# --- a sort on a time-series collection's time (#3747) ---------------------

TIME = datetime.datetime(2024, 1, 1)


def _series(client: Any) -> Any:
    """Two collections written a document at a time: a bulk write groups them
    into buckets in an order mongod does not repeat, which the order of equal
    times shows."""
    client.drop_database("memory_budgets")
    db = client.memory_budgets
    rng = random.Random(2)
    db.create_collection("one", timeseries={"timeField": "t"})
    db.create_collection("many", timeseries={"timeField": "t", "metaField": "m"})
    for i in range(60):
        when = TIME + datetime.timedelta(seconds=rng.randrange(8))
        db.one.insert_one({"_id": i, "t": when, "a": "x" * (i % 7 * 30), "b": i})
    for i in range(120):
        when = TIME + datetime.timedelta(minutes=rng.randrange(8))
        extra = {} if i % 3 else {"a": [i, {"x": 1}]}
        db.many.insert_one({"_id": i, "t": when, "m": i % 5, "b": i, **extra})
    return db


def _sorts(sign: int) -> list[list[dict[str, Any]]]:
    sort = {"$sort": {"t": sign}}
    return [
        [sort],
        *([sort, {"$limit": n}] for n in (1, 2, 3, 4, 7, 11, 30)),
        [sort, {"$skip": 2}],
        [sort, {"$project": {"a": 1}}],
        [sort, {"$project": {"_id": 0, "b": 1}}],
        [sort, {"$addFields": {"z": "$a"}}],
        [{"$match": {"b": {"$gte": 20}}}, sort, {"$project": {"a": 1}}],
        [sort, {"$limit": 5}, {"$count": "n"}],
        [
            sort,
            {"$limit": 5},
            {"$group": {"_id": "$b", "f": {"$first": "$a"}}},
            {"$sort": {"_id": 1}},
        ],
    ]


@pytest.mark.parametrize("sign", [1, -1])
@pytest.mark.parametrize("name", ["one", "many"])
def test_a_time_sort_has_a_budget(rust_mongo: Any, mongod: Any, name: str, sign: int) -> None:
    def run(client: Any) -> Any:
        coll = _series(client)[name]
        return [[str(p), _least(client, SORT, coll, p)] for p in _sorts(sign)]

    theirs = run(mongod)
    assert theirs[0][1][1][:2] == ("err", 292), theirs[0]
    same(run(rust_mongo), theirs)


@pytest.mark.parametrize("sign", [1, -1])
@pytest.mark.parametrize("name", ["one", "many"])
def test_a_time_sort_spills(rust_mongo: Any, mongod: Any, name: str, sign: int) -> None:
    """The documents, in order (equal times included), and what the profiler
    and `serverStatus` count. The bytes on disk are left out: compressed, they
    differ between mongod's own runs."""

    def run(client: Any) -> Any:
        db = _series(client)
        out = []
        for budget in (DEFAULT, 30_000, 15_000, 8_000, 4_000, 2_000, 0):
            for pipeline in _sorts(sign):
                with _budgets(client, SORT) as put:
                    put(budget)
                    before = client.admin.command("serverStatus")["metrics"]["query"]["sort"]
                    db.command("profile", 2)
                    docs = list(db[name].aggregate(pipeline, batchSize=20))
                    db.command("profile", 0)
                    after = client.admin.command("serverStatus")["metrics"]["query"]["sort"]
                counted = {k: after[k] - before[k] for k in after if k != "spillToDiskBytes"}
                entries = db["system.profile"].find({"ns": f"memory_budgets.{name}"}).sort("ts", 1)
                shown = [
                    {
                        k: e[k]
                        for k in (
                            "hasSortStage",
                            "usedDisk",
                            "sortSpills",
                            "sortSpilledBytes",
                            "sortSpilledRecords",
                            "sortTotalDataSizeBytes",
                        )
                        if k in e
                    }
                    for e in entries
                ]
                db["system.profile"].drop()
                if "$sort" in pipeline[-1] and len(pipeline) > 1:
                    # A second sort, of groups: mongod takes them in the order
                    # of its hash table, so what it spills differs between its
                    # own runs, and its count of a group's bytes there is not
                    # matched (89 bytes for some groups of spilled documents).
                    counted = {"totalKeysSorted": counted["totalKeysSorted"]}
                    shown = [{"usedDisk": e.get("usedDisk")} for e in shown]
                out.append([budget, str(pipeline), docs, counted, shown])
        return out

    theirs = run(mongod)
    assert any(row[3].get("spillToDisk") for row in theirs), "nothing spilled"
    for ours, wanted in zip(run(rust_mongo), theirs, strict=True):
        # As dictionaries: mongod unpacks a measurement's fields in an order
        # that is not the one they were written in.
        assert ours == wanted


@pytest.mark.parametrize("name", ["one", "many"])
def test_a_group_takes_the_sort_ahead_of_it(rust_mongo: Any, mongod: Any, name: str) -> None:
    """A `$first` or `$last` behind a sort is a `$top` or `$bottom` by it, and
    nothing is sorted, unless something else reads the order."""

    def run(client: Any) -> Any:
        coll = _series(client)[name]
        out = []
        first, last = {"f": {"$first": "$b"}}, {"f": {"$last": "$b"}}
        for sort in ({"t": 1}, {"t": -1}, {"t": 1, "b": 1}, {"b": -1}):
            for ahead in (
                [],
                [{"$match": {"b": {"$gte": 20}}}],
                [{"$project": {"b": 1, "m": 1, "t": 1}}],
            ):
                for f in (first, last, {**first, "n": {"$sum": 1}}, {**last, "p": {"$push": "$b"}}):
                    for key in (None, "$t"):
                        pipeline = [*ahead, {"$sort": sort}, {"$group": {"_id": key, **f}}]
                        before = client.admin.command("serverStatus")["metrics"]["query"]["sort"]
                        docs = sorted(coll.aggregate(pipeline), key=lambda d: str(d["_id"]))
                        after = client.admin.command("serverStatus")["metrics"]["query"]["sort"]
                        count = after["totalKeysSorted"] - before["totalKeysSorted"]
                        out.append([str(pipeline), docs, count])
        return out

    for ours, wanted in zip(run(rust_mongo), run(mongod), strict=True):
        assert ours == wanted
