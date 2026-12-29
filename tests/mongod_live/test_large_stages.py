"""`$setWindowFields`, `$bucketAuto`, `$lookup`, `$facet`, `$out` and `$merge`
over more than the server holds at once, against mongod 8.2.11.

As `test_large_pipelines.py`, whose documents and helpers these are: the
answers, their order, the refusals and what was spilled are mongod's, with
the budgets lowered so that 21 MB pass them. A stage that spills refuses to
where the disk has less room than
`internalQuerySpillingMinAvailableDiskSpaceBytes`.
"""

from __future__ import annotations

import re
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any

import pytest
from bson import Decimal128, Int64

from tests.mongod_live.conftest import canonical, mongo_answer, same
from tests.mongod_live.test_large_pipelines import DEFAULT, SORT, loaded  # noqa: F401

WINDOW_BUDGET = "internalDocumentSourceSetWindowFieldsMaxMemoryBytes"
BUCKET_BUDGET = "internalDocumentSourceBucketAutoMaxMemoryBytes"
SORT_BUDGET = "internalQueryMaxBlockingSortMemoryUsageBytes"
JOIN_BUDGET = "internalLookupStageIntermediateDocumentMaxSizeBytes"
FACET_BUDGET = "internalQueryFacetMaxOutputDocSizeBytes"
ROOM = "internalQuerySpillingMinAvailableDiskSpaceBytes"
KEPT = {
    **dict.fromkeys((WINDOW_BUDGET, BUCKET_BUDGET, SORT_BUDGET, JOIN_BUDGET), DEFAULT),
    FACET_BUDGET: DEFAULT,
    "internalDocumentSourceGroupMaxMemoryBytes": DEFAULT,
    "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill": DEFAULT,
    ROOM: 524_288_000,
}


@contextmanager
def knobs(client: Any, **values: int) -> Iterator[None]:
    for name, value in values.items():
        client.admin.command({"setParameter": 1, name: value})
    try:
        yield
    finally:
        for name in values:
            client.admin.command({"setParameter": 1, name: KEPT[name]})


def _spilled(db: Any) -> dict[str, int]:
    query = db.client.admin.command("serverStatus")["metrics"]["query"]
    return {
        f"{stage}.{name}": query[stage][name]
        for stage, names in {
            "sort": ("spillToDisk",),
            "setWindowFields": ("spills", "spilledRecords", "spilledBytes"),
            "bucketAuto": ("spills", "spilledRecords", "spilledBytes"),
        }.items()
        for name in names
    }


def _run(db: Any, coll: str, pipeline: list, disk: bool, **budgets: int) -> tuple:
    with knobs(db.client, **budgets):
        before = _spilled(db)
        answer = mongo_answer(
            lambda: list(db[coll].aggregate(pipeline, allowDiskUse=disk, batchSize=700))
        )
        after = _spilled(db)
    return answer, {name: after[name] - before[name] for name in after}


def _alike(ours: tuple, theirs: tuple) -> None:
    (mine, my_spills), (reference, its_spills) = ours, theirs
    if mine[0] == reference[0] == "ok":
        assert len(mine[1]) == len(reference[1])
        for at, (a, b) in enumerate(zip(mine[1], reference[1], strict=True)):
            if a != b or canonical(a) != canonical(b):
                pytest.fail(f"document {at}: {canonical(a)[:400]}\n  mongod: {canonical(b)[:400]}")
    else:
        assert str(mine)[:600] == str(reference)[:600]
    same(my_spills, its_spills)


def window(output: dict[str, Any], by: str | None = "$g", sort: Any = None) -> dict[str, Any]:
    spec: dict[str, Any] = {"output": output}
    if by:
        spec["partitionBy"] = by
    if sort:
        spec["sortBy"] = sort
    return {"$setWindowFields": spec}


K = {"k": 1}
KEYS = {"$project": {"k": 1, "g": 1, "r": 1, "s": 1}}
WINDOWS: dict[str, list[dict[str, Any]]] = {
    "rank": [window({"r": {"$rank": {}}}, sort=K)],
    "running sum": [
        window({"r": {"$sum": "$k", "window": {"documents": ["unbounded", 0]}}}, sort=K),
        KEYS,
    ],
    "whole partition": [window({"r": {"$sum": "$k"}}), KEYS],
    "whole partition whole": [window({"r": {"$sum": "$k"}})],
    "no partition": [
        window({"r": {"$max": "$k", "window": {"documents": [-3, 40]}}}, by=None, sort=K)
    ],
    "to the end": [
        window({"r": {"$sum": "$k", "window": {"documents": [0, "unbounded"]}}}, sort=K),
        KEYS,
    ],
    "range": [window({"r": {"$sum": 1, "window": {"range": [-30, 30]}}}, sort=K), KEYS],
    "shift": [window({"r": {"$shift": {"output": "$p", "by": 200}}}, sort=K), {"$unset": "p"}],
    "push": [
        window({"r": {"$push": "$k", "window": {"documents": [-5, 5]}}}, by="$h", sort=K),
        KEYS,
    ],
    "holds the text": [
        window({"r": {"$last": "$p"}}, sort=K),
        {"$group": {"_id": "$g", "n": {"$sum": {"$strLenCP": "$r"}}}},
        {"$sort": {"_id": 1}},
    ],
    "partitions of two types": [
        window(
            {"r": {"$sum": 1}},
            by={"$cond": [{"$mod": ["$_id", 2]}, {"$toDouble": "$g"}, "$g"]},
        ),
        KEYS,
    ],
}


@pytest.mark.parametrize("size", [DEFAULT, 6_000_000, 1_500_000])
@pytest.mark.parametrize("pipeline", WINDOWS.values(), ids=WINDOWS)
def test_a_large_window_answers_and_spills_as_mongods(
    loaded: tuple[Any, Any],  # noqa: F811
    pipeline: list,
    size: int,
) -> None:
    for disk in (True, False):
        _alike(*(_run(db, "c", pipeline, disk, **{WINDOW_BUDGET: size}) for db in loaded))


BUCKETS: dict[str, list[dict[str, Any]]] = {
    "count": [{"$bucketAuto": {"groupBy": "$k", "buckets": 7}}],
    "first": [
        {"$bucketAuto": {"groupBy": "$k", "buckets": 9, "output": {"d": {"$first": "$$ROOT"}}}}
    ],
    "push": [
        {"$bucketAuto": {"groupBy": "$g", "buckets": 4, "output": {"k": {"$push": "$k"}}}},
    ],
    "granular": [{"$bucketAuto": {"groupBy": "$k", "buckets": 6, "granularity": "R5"}}],
    "ties": [{"$bucketAuto": {"groupBy": "$g", "buckets": 30}}],
    "computed": [
        {
            "$bucketAuto": {
                "groupBy": {"$multiply": ["$k", -1.5]},
                "buckets": 5,
                "output": {"p": {"$max": "$p"}, "n": {"$sum": 1}},
            }
        }
    ],
}


@pytest.mark.parametrize("size", [DEFAULT, 5_000_000, 400_000])
@pytest.mark.parametrize("pipeline", BUCKETS.values(), ids=BUCKETS)
def test_large_buckets_answer_and_spill_as_mongods(
    loaded: tuple[Any, Any],  # noqa: F811
    pipeline: list,
    size: int,
) -> None:
    for disk in (True, False):
        _alike(*(_run(db, "c", pipeline, disk, **{BUCKET_BUDGET: size}) for db in loaded))


ALL = {"$lookup": {"from": "c", "pipeline": [], "as": "m"}}
EACH = {"$lookup": {"from": "c", "localField": "_id", "foreignField": "g", "as": "m"}}
SELF = {"$lookup": {"from": "c", "localField": "g", "foreignField": "g", "as": "m"}}
UNWIND = {"$unwind": "$m"}
SIZE = {"$project": {"n": {"$size": "$m"}}}
NONE = {"$lookup": {"from": "c", "localField": "no", "foreignField": "no", "as": "m"}}
JOINS: dict[str, tuple[str, list[dict[str, Any]]]] = {
    "all": ("three", [ALL]),
    "all counted": ("three", [ALL, SIZE]),
    "all unwound": (
        "three",
        [
            ALL,
            UNWIND,
            {"$group": {"_id": "$_id", "n": {"$sum": "$m.k"}}},
            {"$sort": {"_id": 1}},
        ],
    ),
    "all unwound limit": ("three", [ALL, UNWIND, {"$limit": 5_000}, {"$count": "n"}]),
    "null counted": ("three", [NONE, SIZE]),
    "null unwound": ("three", [NONE, UNWIND, {"$project": {"k": "$m.k"}}]),
    "equal": ("small", [EACH, {"$sort": {"_id": 1}}]),
    "equal counted": ("small", [EACH, SIZE, {"$sort": {"_id": 1}}]),
    "equal unwound": ("small", [EACH, UNWIND, {"$project": {"k": "$m.k"}}]),
    "a fan of a million": ("c", [SELF, UNWIND, {"$count": "n"}]),
    "a fan and a limit": ("c", [SELF, UNWIND, {"$limit": 2_000}, {"$project": {"m.k": 1}}]),
    "kept when empty": (
        "small",
        [
            {"$lookup": {"from": "c", "localField": "n", "foreignField": "g", "as": "m"}},
            {"$unwind": {"path": "$m", "preserveNullAndEmptyArrays": True}},
        ],
    ),
}


@pytest.mark.parametrize("name", list(JOINS))
def test_a_join_of_more_than_is_held_answers_as_mongods(
    loaded: tuple[Any, Any],  # noqa: F811
    name: str,
) -> None:
    coll, pipeline = JOINS[name]
    for disk in (True, False):
        _alike(*(_run(db, coll, pipeline, disk) for db in loaded))


@pytest.mark.parametrize("disk", [True, False])
@pytest.mark.parametrize("classic", [False, True])
@pytest.mark.parametrize("name", ["all counted", "all unwound", "null counted", "null unwound"])
def test_a_joined_array_past_its_limit_is_refused_as_mongods(
    loaded: tuple[Any, Any],  # noqa: F811
    name: str,
    classic: bool,
    disk: bool,
) -> None:
    """146 from the slot-based engine, 4568 from the classic one, and none
    from a hash join, which needs the disk."""
    coll, pipeline = JOINS[name]
    if classic:
        pipeline = [{"$_internalInhibitOptimization": {}}, *pipeline]
    _alike(*(_run(db, coll, pipeline, disk, **{JOIN_BUDGET: 16_793_600}) for db in loaded))


REST = {"$match": {"g": {"$gt": 3}}}
FACETS: dict[str, dict[str, list[dict[str, Any]]]] = {
    "all": {"a": []},
    "two": {"a": [{"$match": {"g": 3}}], "b": [REST, {"$project": {"p": 1}}]},
    "sorted": {"a": [SORT, {"$project": {"k": 1}}], "b": [{"$sort": {"k": -1}}, {"$limit": 900}]},
    "sorted alone": {"a": [SORT, {"$project": {"k": 1}}]},
    "a sort and a limit": {"a": [SORT, {"$project": {"k": 1}}], "d": [{"$limit": 400}]},
    "windows": {
        "a": [window({"r": {"$rank": {}}}, sort=K), {"$count": "n"}],
        "b": [{"$bucketAuto": {"groupBy": "$k", "buckets": 3}}],
    },
    "grouped": {
        "a": [
            {"$group": {"_id": "$h", "d": {"$first": "$$ROOT"}}},
            {"$sort": {"_id": 1}},
            {"$project": {"d": "$d.k"}},
        ],
        "b": [{"$count": "n"}],
    },
}


@pytest.mark.parametrize("size", [DEFAULT, 5_000_000])
@pytest.mark.parametrize("facets", FACETS.values(), ids=FACETS)
def test_a_large_facet_answers_as_mongods(
    loaded: tuple[Any, Any],  # noqa: F811
    facets: dict,
    size: int,
) -> None:
    budgets = {SORT_BUDGET: size, FACET_BUDGET: size}
    if size != DEFAULT:
        budgets[FACET_BUDGET] = max(size, 16_793_600)
    for disk in (True, False):
        ours, theirs = (_run(db, "c", [{"$facet": facets}], disk, **budgets) for db in loaded)
        if len(facets) > 1:
            # A document is one for all of them, and grows by what each reads
            # of it: a sort's files come to a few blocks more or less.
            ours, theirs = (ours[0], {}), (theirs[0], {})
        _alike(ours, theirs)


WRITES: dict[str, list[dict[str, Any]]] = {
    "out": [{"$out": "written"}],
    "out sorted": [SORT, {"$out": "written"}],
    "out unwound": [{"$unwind": "$a"}, {"$unset": "_id"}, {"$out": "written"}],
    "out refused": [{"$set": {"_id": {"$mod": ["$_id", 3_000]}}}, {"$out": "written"}],
    "merge": [{"$merge": "written"}],
    "merge replaced": [
        {"$set": {"p": "$k"}},
        {"$merge": {"into": "written", "whenMatched": "replace"}},
    ],
    "merge kept": [{"$merge": {"into": "written", "whenMatched": "keepExisting"}}],
    "merge piped": [
        {
            "$merge": {
                "into": "written",
                "whenMatched": [{"$set": {"n": {"$add": ["$k", "$$new.k"]}}}],
            }
        }
    ],
    "merge refused": [{"$merge": {"into": "written", "whenMatched": "fail"}}],
    "merge nothing new": [
        {"$merge": {"into": "written", "whenMatched": "replace", "whenNotMatched": "discard"}}
    ],
    "merge not matched": [
        {"$merge": {"into": "written", "whenMatched": "replace", "whenNotMatched": "fail"}}
    ],
}


@pytest.mark.parametrize("name", list(WRITES))
def test_a_large_result_is_written_as_mongods_writes_it(
    loaded: tuple[Any, Any],  # noqa: F811
    name: str,
) -> None:
    """Batches: what one that is refused had written stays."""
    found = []
    for db in loaded:
        db.written.drop()
        if "merge" in name:
            db.written.insert_many([{"_id": i, "k": -i} for i in range(2_900, 3_100)])
        answer = mongo_answer(lambda db=db: list(db.c.aggregate(WRITES[name], allowDiskUse=True)))
        kept = list(db.written.find({}, {"p": 0}).sort([("_id", 1), ("k", 1), ("a", 1)]))
        if name == "out unwound":
            for doc in kept:
                del doc["_id"]
            kept.sort(key=canonical)
        others = sorted(n for n in db.list_collection_names() if n.startswith("tmp."))
        said = re.sub(r"agg_out\.[-0-9a-f]{36}", "agg_out.<uuid>", str(answer))
        found.append((said[:600], len(kept), kept, others))
    same(*found)


SPILLS: dict[str, list[dict[str, Any]]] = {
    "sort": [SORT],
    "sort classic": [{"$_internalInhibitOptimization": {}}, SORT],
    "group": [{"$group": {"_id": "$k", "d": {"$first": "$$ROOT"}}}],
    "group classic": [
        {"$_internalInhibitOptimization": {}},
        {"$group": {"_id": "$k", "d": {"$first": "$$ROOT"}}},
    ],
    "window": [window({"r": {"$sum": "$k"}})],
    "bucketAuto": [
        {"$bucketAuto": {"groupBy": "$k", "buckets": 3, "output": {"d": {"$first": "$p"}}}}
    ],
}


@pytest.mark.parametrize("pipeline", SPILLS.values(), ids=SPILLS)
def test_a_spill_is_refused_where_the_disk_has_no_room(
    loaded: tuple[Any, Any],  # noqa: F811
    pipeline: list,
) -> None:
    from tests.mongod_live.test_large_pipelines import budget

    found = []
    for db in loaded:
        with (
            budget(db.client, 3_000_000),
            knobs(
                db.client,
                **{ROOM: 10**15, WINDOW_BUDGET: 3_000_000, BUCKET_BUDGET: 3_000_000},
            ),
        ):
            code, *rest = mongo_answer(lambda db=db: list(db.c.aggregate(pipeline)))
        # How much there is changes from one server to the next.
        text = str(rest)
        found.append((code, text[:60], text[text.index(" is less than") :][:120]))
    same(*found)


def test_how_much_room_a_spill_wants_is_a_parameter(loaded: tuple[Any, Any]) -> None:  # noqa: F811
    for value in (-1, "a", 1.5, 0, 2**40, 524_288_000):
        ours, theirs = (
            mongo_answer(
                lambda db=db, value=value: db.client.admin.command({"setParameter": 1, ROOM: value})
            )
            for db in loaded
        )
        said = [a[1]["was"] if a[0] == "ok" else a for a in (ours, theirs)]
        assert said[0] == said[1]


VALUES: dict[str, list[Any]] = {
    "numbers": [1, 1.0, 1, Int64(1), 2, Decimal128("1"), 1],
    "zeros": [0, -0.0, 0.0, 0, -0.0],
    "not numbers": [float("nan"), Decimal128("NaN"), float("nan"), 1],
    "documents": [{"a": 1}, {"a": 1.0}, {"a": 1}, {"a": Int64(1)}],
    "nulls": [None, "missing", None, "missing", 1],
    "strings": ["a", "A", "a", "b", "A"],
    "booleans": [True, 1, False, 0],
}


@pytest.mark.parametrize("stage", ["$setWindowFields", "$_internalSetWindowFields"])
@pytest.mark.parametrize("values", VALUES.values(), ids=VALUES)
def test_values_that_compare_equal_are_one_partition(
    loaded: tuple[Any, Any],  # noqa: F811
    values: list,
    stage: str,
) -> None:
    """`1` and `1.0` were two partitions while few documents were held."""
    spec = window({"r": {"$sum": 1}, "f": {"$first": "$_id"}}, sort={"_id": 1})["$setWindowFields"]
    for collation in (None, {"locale": "en", "strength": 1}):
        found = []
        for db in loaded:
            db.values.drop()
            db.values.insert_many(
                [{"_id": i, **({} if v == "missing" else {"g": v})} for i, v in enumerate(values)]
            )
            rows = db.values.aggregate([{stage: spec}], collation=collation)
            found.append([(d["_id"], d["r"], d["f"]) for d in rows])
        same(*found)
