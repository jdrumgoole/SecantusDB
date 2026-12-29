"""`numInterruptChecks` on a `Slow query` line, against a live mongod (RM-360).

mongod counts each time an operation checks whether it was killed or ran
out of time (`OperationContext::checkForInterruptNoAssert`), and the count
is its code structure: one at dispatch, one per lock it is granted, one per
index scan its planner builds and one when planning is done, the express
executor's, a getMore's once it has its cursor, one as a cursor left open
is checked back in, one for the lock it takes to read the storage
statistics for the line, and two per yield (the yield's, and the lock it
takes again). This server makes those checks where mongod makes them, and
counts them; each scenario compares the count, and the yields, line for
line. Both servers run with time-based yields off, so the counts are the
operation's own and not the machine's.

A write counts the checks of what follows it too: a retryable write's
session check-out, the reads of the system's latest optime a write that
logged nothing makes for its client's last op (its global IS lock and the
transition lock beside it, twice when the client's last op was already the
system's), and its write concern's waits -- the oplog's holes, the journal
flush for `j`, the commit point for `majority`, each a check before it
waits and one when it wakes.

A walk of a whole index -- the scan a sort is read in, or a hinted index
with no predicate on its leading field -- is built outside mongod's access
planner (`QueryPlannerAccess::scanWholeIndex`) and makes no check.

An `aggregate` that mongod's query layer runs whole checks as a `find` does.
One that reads through its cursor stage checks once for each buffer that
stage fills -- the global IS it takes for it -- and its stages tick the
pipeline's interrupt checker once per `getNext`, checking every 128th
tick; the checker lives with the cursor, so a `getMore` goes on counting
where the batch before stopped. A `$limit` stops asking its source once it has
passed its count, and a cursor stage over a plan with a limit fills one
buffer to it, with no first buffer of 32. Such a `getMore` takes no lock of its own,
and so reads no storage statistics unless it filled a buffer. A `$match`
or `$redact` left after the read pulls from its source until a document
passes, the calls behind those it drops counting with the next it passes on.

A `$sort` after a `$group` the slot-based engine runs reads the groups
through the cursor stage in the same way: a global IS per buffer, and a
tick for each document the `$sort` pulls from it, each it passes on, and
each end found; so does a `$sort` after stages that pass one document on
for each they take (`$addFields`, `$set`, `$unset`, `$project`,
`$replaceRoot`, `$replaceWith`), each of them pulled once per document and
once more for the end, a `$limit` after the `$sort` folding into it; and
a classic `$group` or `$count` after such stages, which pulls them as a
limited `$sort` does, the stages after it passing on its groups as the
stages before it pass on documents, a `$sort` among them pulling them all,
a `$skip` pulling those it drops and a `$limit` answering the end without
asking once it has passed its count; two `$skip`s side by side run as one
of their sum and two `$limit`s as the smaller, as mongod's optimizer folds
them, while a `$skip` and a `$limit` stay as written; a `$match` after a
`$skip` or `$limit` pulls until a group passes, as one after the read does,
and so does a `$redact`, while an `$unwind` pulls again once it has passed
on the array it holds. A `$limit` right after an `$unwind` that keeps empty
arrays is copied ahead of it, and a `$sort` that takes in a `$limit` passes
on no more than it kept; one after a `$redact` or `$unwind` drains what that
passed on, not every group. A second `$group` or `$count` drains the stages
before it as a `$sort` does and passes on its own groups, a `$count` through
the `$project` mongod expands it into. A `$match`, `$redact` or `$unwind`
before the first `$group`, `$count` or closing `$sort` is pulled once for
each document it passes on, not each it takes, and once more for the end.

What this server does not count yet prints no field, and is RM-360's
remainder: plans with several candidates, the pipelines it does not model,
`findAndModify`, DDL, and the write concerns whose waits are not modelled
(`fsync`, a numbered `w` above 1, a tag, `majority` with `j: false`).
"""

from __future__ import annotations

import contextlib
import random
from collections.abc import Callable
from typing import Any

import pytest
from pymongo import WriteConcern
from pymongo.errors import BulkWriteError

from tests.backlog.opdebug import fresh, logged, no_timed_yields, seed


def _seed_many(db: Any) -> None:
    db.c.insert_many([{"_id": n, "x": n, "y": n % 3, "z": n % 2} for n in range(300)])
    db.c.create_index("x")


def _compound(db: Any) -> None:
    db.c.insert_many([{"_id": n, "x": n, "y": n % 3} for n in range(12)])
    db.c.create_index([("x", 1), ("y", 1)])


def _documents(n: int) -> Callable[[Any], Any]:
    """`n` documents, each with an array of none to three elements, over an
    index on `x`: enough to fill several cursor-stage buffers (32, then
    twice as many each time) and to cross the pipeline checker's 128 ticks
    inside and between batches."""

    def setup(db: Any) -> None:
        db.c.insert_many(
            [{"_id": n, "x": n, "y": n % 3, "z": n % 2, "a": list(range(n % 4))} for n in range(n)]
        )
        db.c.create_index("x")

    return setup


def _arrays(n: int) -> Callable[[Any], Any]:
    """Twelve documents, each with an array `a` of `n` elements."""
    return lambda db: db.c.insert_many([{"_id": i, "a": list(range(n))} for i in range(12)])


def _pipeline(pipeline: list, **kwargs: Any) -> Callable[[Any], Any]:
    return lambda d: list(d.c.aggregate(pipeline, **kwargs))


_ADD = {"$addFields": {"q": 1}}

_MOD = {"$addFields": {"q": {"$mod": ["$x", 3]}}}

_GROUP_A = {"$group": {"_id": "$x", "a": {"$first": "$a"}, "n": {"$sum": "$q"}}}

_KEEPING = {"$unwind": {"path": "$a", "preserveNullAndEmptyArrays": True}}

_REDACT = {"$redact": {"$cond": [{"$eq": ["$n", 1]}, "$$PRUNE", "$$KEEP"]}}

_BY_A = {"$sort": {"a": 1, "_id": 1}}

_AGAIN = {"$group": {"_id": "$n", "k": {"$sum": 1}}}

_EACH = {"$group": {"_id": "$_id", "k": {"$sum": 1}}}

_GROUP_SORT = [{"$group": {"_id": "$y"}}, {"$sort": {"_id": 1}}]


def _groups(n: int) -> Callable[[Any], Any]:
    """`n` documents over an index on `x`, each its own group of `y`."""

    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i, "y": i} for i in range(n)])
        db.c.create_index("x")

    return setup


#: label -> (setup, operation, the commands whose lines are compared).
SCENARIOS: dict[str, tuple[Callable[[Any], Any], Callable[[Any], Any], tuple[str, ...]]] = {
    "ping": (seed, lambda d: d.command("ping"), ("ping",)),
    "buildInfo": (seed, lambda d: d.command("buildInfo"), ("buildInfo",)),
    "find through an index": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}})), ("find",)),
    "find through an index, nothing found": (
        seed,
        lambda d: list(d.c.find({"x": {"$gt": 100}})),
        ("find",),
    ),
    "find through a collection scan": (seed, lambda d: list(d.c.find({"z": 0})), ("find",)),
    "find of everything": (seed, lambda d: list(d.c.find()), ("find",)),
    "find by _id": (seed, lambda d: list(d.c.find({"_id": 3})), ("find",)),
    "find with a blocking sort": (
        seed,
        lambda d: list(d.c.find({"z": 0}).sort("y", 1)),
        ("find",),
    ),
    "find through an index, sorted": (
        seed,
        lambda d: list(d.c.find({"x": {"$gt": 1}}).sort("y", 1)),
        ("find",),
    ),
    "find with a projection": (
        seed,
        lambda d: list(d.c.find({"x": {"$gt": 1}}, {"x": 1, "_id": 0})),
        ("find",),
    ),
    "find with $in": (seed, lambda d: list(d.c.find({"x": {"$in": [1, 2, 3]}})), ("find",)),
    "find through a compound index": (
        _compound,
        lambda d: list(d.c.find({"x": {"$gt": 1}, "y": 1})),
        ("find",),
    ),
    "find of a collection not there": (seed, lambda d: list(d.nope.find({})), ("find",)),
    "find and its getMores": (
        _seed_many,
        lambda d: list(d.c.find({"x": {"$gte": 0}}, batch_size=100)),
        ("find", "getMore"),
    ),
    "find by a scan and its getMores": (
        _seed_many,
        lambda d: list(d.c.find({}, batch_size=100)),
        ("find", "getMore"),
    ),
    "count with no query": (seed, lambda d: d.command("count", "c"), ("count",)),
    "count through an index": (
        seed,
        lambda d: d.command("count", "c", query={"x": {"$gt": 3}}),
        ("count",),
    ),
    "count through a scan": (
        seed,
        lambda d: d.command("count", "c", query={"z": 0}),
        ("count",),
    ),
    "count by _id": (seed, lambda d: d.command("count", "c", query={"_id": 3}), ("count",)),
    "count of a collection not there": (
        seed,
        lambda d: d.command("count", "nope", query={"z": 0}),
        ("count",),
    ),
    "distinct through an index": (
        seed,
        lambda d: d.c.distinct("y", {"x": {"$lt": 7}}),
        ("distinct",),
    ),
    "distinct by a scan": (seed, lambda d: d.c.distinct("y"), ("distinct",)),
    "distinct of an indexed field": (seed, lambda d: d.c.distinct("x"), ("distinct",)),
    "listIndexes": (seed, lambda d: list(d.c.list_indexes()), ("listIndexes",)),
    "listCollections": (seed, lambda d: d.list_collection_names(), ("listCollections",)),
    "collStats": (seed, lambda d: d.command("collStats", "c"), ("collStats",)),
    "find sorted by a walk of a whole index": (
        seed,
        lambda d: list(d.c.find({}).sort("x", -1)),
        ("find",),
    ),
    "find filtered, sorted by a walk of a whole index": (
        seed,
        lambda d: list(d.c.find({"y": 1}).sort("x", 1)),
        ("find",),
    ),
    "find through a hinted index it does not bound": (
        seed,
        lambda d: list(d.c.find({"y": 1}).hint([("x", 1)])),
        ("find",),
    ),
    "count through a hinted index": (
        seed,
        lambda d: d.command("count", "c", query={}, hint={"x": 1}),
        ("count",),
    ),
}


_PIPELINE = ("aggregate", "getMore")

#: Aggregates of a collection: the ones mongod's query layer runs whole, and
#: the ones through its cursor stage whose stages are counted here.
PIPELINES: dict[str, tuple[Callable[[Any], Any], Callable[[Any], Any], tuple[str, ...]]] = {
    "aggregate of nothing but a $match": (
        seed,
        _pipeline([{"$match": {"x": {"$gte": 4}}}]),
        _PIPELINE,
    ),
    "aggregate of no stages": (seed, _pipeline([]), _PIPELINE),
    "aggregate of a $project": (seed, _pipeline([{"$project": {"x": 1}}]), _PIPELINE),
    "aggregate sorted": (seed, _pipeline([{"$sort": {"y": 1}}]), _PIPELINE),
    "aggregate sorted by an index": (_documents(300), _pipeline([{"$sort": {"x": 1}}]), _PIPELINE),
    "aggregate of a $limit": (seed, _pipeline([{"$limit": 4}]), _PIPELINE),
    "aggregate of a $group": (
        seed,
        _pipeline([{"$match": {"x": {"$gt": 2}}}, {"$group": {"_id": "$y", "n": {"$sum": 1}}}]),
        _PIPELINE,
    ),
    "aggregate of a collection not there": (
        seed,
        lambda d: list(d.nope.aggregate([{"$match": {"x": 1}}])),
        _PIPELINE,
    ),
    "aggregate through its cursor stage": (seed, _pipeline([_ADD]), _PIPELINE),
    "aggregate of one buffer, full": (_documents(32), _pipeline([_ADD]), _PIPELINE),
    "aggregate of a first batch, full": (_documents(101), _pipeline([_ADD]), _PIPELINE),
    "aggregate and its getMores": (_documents(1000), _pipeline([_ADD]), _PIPELINE),
    "aggregate in small batches": (_documents(300), _pipeline([_ADD], batchSize=50), _PIPELINE),
    # A first batch of none plans the pipeline's front and reads nothing:
    # 5 on mongod 8.2.11, 6 with an index scan, as a `find` of no batch
    # (measured 2026-11-18); its `getMore` reads it all.
    "aggregate of a first batch of none": (seed, _pipeline([], batchSize=0), _PIPELINE),
    "aggregate of no batch through its cursor stage": (
        seed,
        _pipeline([_ADD], batchSize=0),
        _PIPELINE,
    ),
    "aggregate of no batch over an index": (
        seed,
        _pipeline([{"$match": {"x": {"$gte": 4}}}], batchSize=0),
        _PIPELINE,
    ),
    "aggregate of no batch sorting": (
        seed,
        _pipeline([{"$sort": {"y": 1}}], batchSize=0),
        _PIPELINE,
    ),
    "aggregate of several stages": (
        _documents(300),
        _pipeline(
            [
                {"$match": {"x": {"$gte": 3}}},
                {"$project": {"x": 1, "a": 1}},
                {"$set": {"w": {"$add": ["$x", 1]}}},
                {"$unset": "a"},
                {"$replaceRoot": {"newRoot": {"v": "$w"}}},
            ]
        ),
        _PIPELINE,
    ),
    "aggregate with an $unwind": (_documents(400), _pipeline([{"$unwind": "$a"}]), _PIPELINE),
    "aggregate with an $unwind, batches ending inside a document": (
        _documents(400),
        _pipeline([{"$unwind": "$a"}, {"$set": {"b": 1}}], batchSize=33),
        _PIPELINE,
    ),
    "aggregate with a $skip": (
        _documents(400),
        _pipeline([_ADD, {"$skip": 150}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate with a $limit after an $unwind": (
        _documents(400),
        _pipeline([{"$unwind": "$a"}, {"$limit": 50}]),
        _PIPELINE,
    ),
    "aggregate with a $limit after an $unwind, over several batches": (
        _documents(400),
        _pipeline([{"$unwind": "$a"}, {"$limit": 300}, {"$set": {"b": 1}}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate with a $limit past the end": (
        _documents(400),
        _pipeline([{"$unwind": "$a"}, {"$limit": 5000}]),
        _PIPELINE,
    ),
    "aggregate with a $skip and a $limit after an $unwind": (
        _documents(400),
        _pipeline([{"$unwind": "$a"}, {"$skip": 5}, {"$limit": 20}]),
        _PIPELINE,
    ),
    "aggregate with a $limit after an $addFields": (
        _documents(400),
        _pipeline([_ADD, {"$limit": 50}]),
        _PIPELINE,
    ),
    "aggregate with a $skip between two $unwinds": (
        _documents(400),
        _pipeline([{"$unwind": "$a"}, {"$skip": 5}, {"$unwind": "$a"}], batchSize=60),
        _PIPELINE,
    ),
    # mongod 8.2.11 checks after every tenth element of each evaluation of a
    # `$map`, `$filter` or `$reduce`, its count starting again with the
    # next (RM-360): 9 elements check none, 10 once, 50 five times.
    "aggregate with a $map of 2": (
        seed,
        _pipeline([{"$addFields": {"m": {"$map": {"input": [1, 2], "in": "$$this"}}}}]),
        _PIPELINE,
    ),
    "aggregate with a $map of 9": (
        _arrays(9),
        _pipeline([{"$addFields": {"m": {"$map": {"input": "$a", "in": "$$this"}}}}]),
        _PIPELINE,
    ),
    "aggregate with a $map of 10": (
        _arrays(10),
        _pipeline([{"$addFields": {"m": {"$map": {"input": "$a", "in": "$$this"}}}}]),
        _PIPELINE,
    ),
    "aggregate with a $map of 127": (
        _arrays(127),
        _pipeline([{"$addFields": {"m": {"$map": {"input": "$a", "in": "$$this"}}}}]),
        _PIPELINE,
    ),
    "aggregate with two $maps of 5 and a nested one": (
        _arrays(5),
        _pipeline(
            [
                {
                    "$addFields": {
                        "m": {"$map": {"input": "$a", "in": "$$this"}},
                        "n": {"$map": {"input": "$a", "in": {"$map": {"input": "$a", "in": 1}}}},
                    }
                }
            ]
        ),
        _PIPELINE,
    ),
    "aggregate with a $filter of 50": (
        _arrays(50),
        _pipeline([{"$addFields": {"m": {"$filter": {"input": "$a", "cond": True}}}}]),
        _PIPELINE,
    ),
    "aggregate with a $filter stopped by its limit at 10": (
        _arrays(50),
        _pipeline([{"$addFields": {"m": {"$filter": {"input": "$a", "cond": True, "limit": 10}}}}]),
        _PIPELINE,
    ),
    # A `$sort` after a `$group` mongod's slot-based engine runs reads the
    # groups through the cursor stage: a global IS per buffer it loads, and
    # a tick per `getNext` of the `$sort` and of the cursor stage beneath it
    # (RM-360, measured 8.2.11 2026-11-17: 32 groups 6, 96 groups 8, 300
    # groups 12 and a `getMore` of 3).
    "aggregate sorting three groups": (seed, _pipeline(_GROUP_SORT), _PIPELINE),
    "aggregate sorting 32 groups, one buffer full": (
        _groups(32),
        _pipeline(_GROUP_SORT),
        _PIPELINE,
    ),
    "aggregate sorting 96 groups": (_groups(96), _pipeline(_GROUP_SORT), _PIPELINE),
    "aggregate sorting 101 groups, a first batch full": (
        _groups(101),
        _pipeline(_GROUP_SORT),
        _PIPELINE,
    ),
    "aggregate sorting 400 groups, and its getMore": (
        _groups(400),
        _pipeline(_GROUP_SORT),
        _PIPELINE,
    ),
    "aggregate sorting 300 groups in small batches": (
        _groups(300),
        _pipeline(_GROUP_SORT, batchSize=50),
        _PIPELINE,
    ),
    "aggregate sorting groups, a first batch of none": (
        seed,
        _pipeline(_GROUP_SORT, batchSize=0),
        _PIPELINE,
    ),
    "aggregate sorting 300 groups, a first batch of none": (
        _groups(300),
        _pipeline(_GROUP_SORT, batchSize=0),
        _PIPELINE,
    ),
    "aggregate sorting the groups of a $match": (
        seed,
        _pipeline([{"$match": {"x": {"$gt": 2}}}, *_GROUP_SORT]),
        _PIPELINE,
    ),
    # A `$count`, `$sortByCount` or `$bucket` is a `$group` SBE takes and a
    # `$project` or `$sort` the pipeline runs over the cursor stage, counted
    # as a `$sort` after a `$group` is (RM-360, measured 8.2.11 2026-11-17:
    # a `$count` 5 at any size; a `$sortByCount` of 300 groups 12 and a
    # `getMore` of 3).
    # A `$sort` after stages that pass one document on for each, over a
    # classic read: each is pulled once per document and once for the end,
    # as the cursor stage is (measured 8.2.11, 2026-11-18).
    "aggregate sorting after an $addFields": (
        _documents(300),
        _pipeline([_ADD, {"$sort": {"q": 1, "_id": 1}}]),
        _PIPELINE,
    ),
    "aggregate sorting by an index after an $addFields": (
        _documents(300),
        _pipeline([_ADD, {"$sort": {"x": 1}}]),
        _PIPELINE,
    ),
    "aggregate sorting after a $project the plan takes": (
        _documents(300),
        _pipeline([{"$project": {"y": 1}}, {"$sort": {"y": 1, "_id": 1}}]),
        _PIPELINE,
    ),
    "aggregate sorting after $match, $set and $unset, batches of 40": (
        _documents(400),
        _pipeline(
            [
                {"$match": {"x": {"$gte": 3}}},
                {"$set": {"w": 1}},
                {"$unset": "a"},
                {"$sort": {"y": -1, "_id": 1}},
            ],
            batchSize=40,
        ),
        _PIPELINE,
    ),
    "aggregate sorting after a $replaceRoot, one buffer": (
        _documents(20),
        _pipeline(
            [{"$replaceRoot": {"newRoot": {"v": "$y", "i": "$_id"}}}, {"$sort": {"v": 1, "i": 1}}]
        ),
        _PIPELINE,
    ),
    "aggregate sorting after an $addFields, a first batch of none": (
        _documents(300),
        _pipeline([_ADD, {"$sort": {"q": 1, "_id": 1}}], batchSize=0),
        _PIPELINE,
    ),
    # A `$sort` with a `$limit` after it, over stages that pass one
    # document on for each: the `$limit` folds into the `$sort` (a top-k
    # sort), which still pulls every document through the stages before it.
    "aggregate sorting after an $addFields, limited": (
        _documents(300),
        _pipeline([_ADD, {"$sort": {"q": 1, "_id": 1}}, {"$limit": 5}]),
        _PIPELINE,
    ),
    "aggregate sorting after an $addFields, limited past a batch": (
        _documents(300),
        _pipeline([_ADD, {"$sort": {"q": 1, "_id": 1}}, {"$limit": 150}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate sorting after a $set and $unset, limited, one buffer": (
        _documents(20),
        _pipeline(
            [{"$set": {"w": 1}}, {"$unset": "a"}, {"$sort": {"y": 1, "_id": 1}}, {"$limit": 3}]
        ),
        _PIPELINE,
    ),
    "aggregate sorting after an $addFields, limited, a first batch of none": (
        _documents(300),
        _pipeline([_ADD, {"$sort": {"q": 1, "_id": 1}}, {"$limit": 50}], batchSize=0),
        _PIPELINE,
    ),
    "aggregate counting": (_groups(300), _pipeline([{"$count": "n"}]), _PIPELINE),
    "aggregate counting groups": (
        seed,
        _pipeline([{"$group": {"_id": "$y"}}, {"$count": "n"}]),
        _PIPELINE,
    ),
    "aggregate with a $sortByCount of 300": (
        _groups(300),
        _pipeline([{"$sortByCount": "$y"}]),
        _PIPELINE,
    ),
    "aggregate with a $sortByCount of groups": (
        _groups(300),
        _pipeline([{"$group": {"_id": "$y"}}, {"$sortByCount": "$_id"}]),
        _PIPELINE,
    ),
    "aggregate with a $bucket": (
        _groups(300),
        _pipeline([{"$bucket": {"groupBy": "$y", "boundaries": [0, 1000]}}]),
        _PIPELINE,
    ),
    # 49 buckets, the most SBE takes: a `$bucket` of 50 is a `$switch` of 50
    # branches, which keeps its `$group` classic.
    "aggregate with a $bucket of 49 buckets": (
        _groups(300),
        _pipeline([{"$bucket": {"groupBy": "$y", "boundaries": [*range(0, 294, 6), 1000]}}]),
        _PIPELINE,
    ),
    "aggregate with a $reduce of 50": (
        _arrays(50),
        _pipeline(
            [
                {
                    "$addFields": {
                        "m": {"$reduce": {"input": "$a", "initialValue": 0, "in": "$$value"}}
                    }
                }
            ]
        ),
        _PIPELINE,
    ),
    # A classic `$group` or `$count` closing stages that pass one document
    # on for each pulls every document through them, as a limited `$sort`
    # does, and passes its groups on (measured 8.2.11, 2026-11-28).
    "aggregate counting after an $addFields": (
        _documents(300),
        _pipeline([_ADD, {"$count": "n"}]),
        _PIPELINE,
    ),
    "aggregate counting after an $addFields, one buffer": (
        _documents(20),
        _pipeline([_ADD, {"$count": "n"}]),
        _PIPELINE,
    ),
    "aggregate counting after a $set and $unset": (
        _documents(300),
        _pipeline([{"$set": {"w": 1}}, {"$unset": "a"}, {"$count": "n"}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, three groups": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$y"}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, a group each": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$_id"}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, batches of 40": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$_id"}}], batchSize=40),
        _PIPELINE,
    ),
    # Stages after that `$group` that pass one document on for each tick
    # once per document returned, and a `$sort` after it pulls every group
    # (measured 8.2.11, 2026-11-28: 300 groups then a `$project` 15 and a
    # `getMore` of 5; then a `$sort` 16 and 4).
    "aggregate grouping after an $addFields, then a $project": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$y"}}, {"$project": {"k": "$_id"}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, a group each, then a $project": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$_id"}}, {"$project": {"k": "$_id"}}]),
        _PIPELINE,
    ),
    "aggregate counting after an $addFields, then an $addFields": (
        _documents(300),
        _pipeline([_ADD, {"$count": "n"}, {"$addFields": {"m": 1}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $sort": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$y"}}, {"$sort": {"_id": 1}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, a group each, then a $sort": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$_id"}}, {"$sort": {"_id": -1}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $project, none first": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$_id"}}, {"$project": {"k": "$_id"}}], batchSize=0),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $sort and $project, batches of 40": (
        _documents(300),
        _pipeline(
            [_ADD, {"$group": {"_id": "$_id"}}, {"$sort": {"_id": -1}}, {"$project": {"k": 1}}],
            batchSize=40,
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, a group each, then a $set and $unset": (
        _documents(300),
        _pipeline([_ADD, {"$group": {"_id": "$_id"}}, {"$set": {"a": 1}}, {"$unset": "a"}]),
        _PIPELINE,
    ),
    "aggregate matching after an $addFields": (
        _documents(300),
        _pipeline([_MOD, {"$match": {"q": 0}}]),
        _PIPELINE,
    ),
    "aggregate matching after an $addFields, batches of 40": (
        _documents(300),
        _pipeline([_MOD, {"$match": {"q": 0}}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate matching nothing after an $addFields": (
        _documents(300),
        _pipeline([_MOD, {"$match": {"q": 5}}]),
        _PIPELINE,
    ),
    "aggregate redacting after an $addFields": (
        _documents(300),
        _pipeline(
            [_MOD, {"$redact": {"$cond": [{"$eq": ["$q", 0]}, "$$KEEP", "$$PRUNE"]}}],
            batchSize=40,
        ),
        _PIPELINE,
    ),
    "aggregate matching on a field an $addFields renames": (
        _documents(300),
        _pipeline([{"$addFields": {"q": "$y"}}, {"$match": {"q": 0}}]),
        _PIPELINE,
    ),
    "aggregate matching after an $addFields, then a $project": (
        _documents(300),
        _pipeline([_MOD, {"$match": {"q": 0}}, {"$project": {"q": 1}}], batchSize=40),
        _PIPELINE,
    ),
    # A `$limit` after a `$sort` after that `$group` folds into the
    # `$sort`, which pulls every group (RM-360).
    "aggregate grouping after an $addFields, then a $sort and $limit": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$sort": {"_id": 1}}, {"$limit": 50}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $sort, $skip and $limit, batches of 20": (
        _documents(300),
        _pipeline(
            [_MOD, {"$group": {"_id": "$x"}}, {"$sort": {"_id": -1}}, {"$skip": 5}, {"$limit": 60}],
            batchSize=20,
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $limit": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$limit": 50}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $limit, batches of 40": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$limit": 150}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $limit past the end": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$limit": 400}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, three groups, then a $limit": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$y"}}, {"$limit": 2}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $skip": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$skip": 7}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $skip, batches of 40": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$skip": 7}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $skip past the end": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$skip": 400}]),
        _PIPELINE,
    ),
    "aggregate counting after an $addFields, then a $skip": (
        _documents(300),
        _pipeline([_MOD, {"$count": "n"}, {"$skip": 1}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $project and a $limit": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$project": {"_id": 1}}, {"$limit": 20}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $skip, $project, $limit, batches of 50": (
        _documents(300),
        _pipeline(
            [
                _MOD,
                {"$group": {"_id": "$x"}},
                {"$skip": 3},
                {"$project": {"_id": 1}},
                {"$limit": 120},
            ],
            batchSize=50,
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $limit and $project, none first": (
        _documents(300),
        _pipeline(
            [_MOD, {"$group": {"_id": "$x"}}, {"$limit": 60}, {"$project": {"_id": 1}}], batchSize=0
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $sort and $skip, batches of 40": (
        _documents(300),
        _pipeline(
            [_MOD, {"$group": {"_id": "$x"}}, {"$sort": {"_id": -1}}, {"$skip": 10}], batchSize=40
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $sort, $project, $skip": (
        _documents(300),
        _pipeline(
            [
                _MOD,
                {"$group": {"_id": "$x"}},
                {"$sort": {"_id": -1}},
                {"$project": {"_id": 1}},
                {"$skip": 250},
            ]
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $skip and a $limit": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$skip": 7}, {"$limit": 50}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $skip and a $limit, batches of 40": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$skip": 7}, {"$limit": 150}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $limit and a $skip": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$limit": 50}, {"$skip": 7}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $limit and a $skip, batches of 40": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$limit": 150}, {"$skip": 7}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then two $limits": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$limit": 50}, {"$limit": 20}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then two $skips": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$skip": 7}, {"$skip": 5}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then two $skips, batches of 40": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$skip": 7}, {"$skip": 5}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $skip, $limit, $skip": (
        _documents(300),
        _pipeline([_MOD, {"$group": {"_id": "$x"}}, {"$skip": 3}, {"$limit": 100}, {"$skip": 4}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $skip and a $match": (
        _documents(300),
        _pipeline(
            [
                _MOD,
                {"$group": {"_id": "$x", "n": {"$sum": "$q"}}},
                {"$skip": 3},
                {"$match": {"n": 1}},
            ]
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $limit and a $match, batches of 20": (
        _documents(300),
        _pipeline(
            [
                _MOD,
                {"$group": {"_id": "$x", "n": {"$sum": "$q"}}},
                {"$limit": 200},
                {"$match": {"n": {"$ne": 2}}},
            ],
            batchSize=20,
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $skip, a $match and a $limit": (
        _documents(300),
        _pipeline(
            [
                _MOD,
                {"$group": {"_id": "$x", "n": {"$sum": "$q"}}},
                {"$skip": 1},
                {"$match": {"n": 0}},
                {"$limit": 30},
            ]
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind, batches of 40": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind, none first": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}], batchSize=0),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind of a missing field": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$zz"}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind and a $project": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}, {"$project": {"a": 1}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind, a $skip and a $match": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}, {"$skip": 5}, {"$match": {"n": {"$ne": 2}}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind and a $limit, batches of 40": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}, {"$limit": 150}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind that keeps all and a $limit": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, _KEEPING, {"$limit": 150}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $project, keeping $unwind, $limit": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$project": {"a": 1}}, _KEEPING, {"$limit": 50}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $sort, an $unwind and a $limit": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$sort": {"_id": 1}}, {"$unwind": "$a"}, {"$limit": 50}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $sort, keeping $unwind, $limit, batches of 20": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$sort": {"_id": 1}}, _KEEPING, {"$limit": 50}], batchSize=20),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $redact, $unwind and a $sort ahead of it": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, _REDACT, {"$unwind": "$a"}, {"$sort": {"_id": 1}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $unwind and $sort on its array": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}, _BY_A]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $unwind and $sort on its array, batches of 40": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}, _BY_A], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $unwind and $sort on its array, none first": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}, _BY_A], batchSize=0),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then keeping $unwind, $sort, $limit, batches of 40": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, _KEEPING, _BY_A, {"$limit": 50}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind, $sort and $skip": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, {"$unwind": "$a"}, _BY_A, {"$skip": 9}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind, $project and $sort": (
        _documents(300),
        _pipeline(
            [_MOD, _GROUP_A, {"$unwind": "$a"}, {"$project": {"a": 1}}, {"$sort": {"_id": 1}}]
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $redact and a $sort": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, _REDACT, {"$sort": {"_id": 1}}]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $redact and a $sort, batches of 40": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, _REDACT, {"$sort": {"_id": 1}}], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $redact, a $sort and a $limit past its end": (
        _documents(300),
        _pipeline(
            [_MOD, _GROUP_A, _REDACT, {"$sort": {"_id": 1}}, {"$limit": 250}, {"$unwind": "$a"}]
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $redact, an $unwind and a $sort": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, _REDACT, {"$unwind": "$a"}, _BY_A]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then an $unwind, $sort, $redact and $unwind": (
        _documents(300),
        _pipeline(
            [_MOD, _GROUP_A, {"$unwind": "$a"}, _BY_A, _REDACT, {"$unwind": "$n"}], batchSize=40
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $redact": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, _REDACT]),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $redact, batches of 40": (
        _documents(300),
        _pipeline([_MOD, _GROUP_A, _REDACT], batchSize=40),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $sort, a $redact, an $unwind and a $skip": (
        _documents(300),
        _pipeline(
            [_MOD, _GROUP_A, {"$sort": {"_id": 1}}, _REDACT, {"$unwind": "$a"}, {"$skip": 9}]
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then a $sort, a $limit and a $match": (
        _documents(300),
        _pipeline(
            [_MOD, _GROUP_A, {"$sort": {"_id": 1}}, {"$limit": 50}, {"$match": {"n": {"$ne": 2}}}]
        ),
        _PIPELINE,
    ),
    "aggregate grouping after an $addFields, then $sort, $skip, $limit, $match, batches of 20": (
        _documents(300),
        _pipeline(
            [
                _MOD,
                _GROUP_A,
                {"$sort": {"_id": 1}},
                {"$skip": 9},
                {"$limit": 50},
                {"$match": {"n": {"$ne": 2}}},
            ],
            batchSize=20,
        ),
        _PIPELINE,
    ),
}

#: Stages after a classic `$group` of 300 groups that group them again: the
#: second `$group` or `$count` drains the stages before it, and passes on
#: its own groups.
_REGROUPED: dict[str, tuple[list, dict[str, Any]]] = {
    "a $group": ([_AGAIN], {}),
    "a $group of as many groups": ([_EACH], {}),
    "a $group of as many groups, batches of 40": ([_EACH], {"batchSize": 40}),
    "a $group of as many groups, batchSize 0": ([_EACH], {"batchSize": 0}),
    "a $project and a $group": ([{"$project": {"n": 1}}, _EACH], {}),
    "a $sort and a $group": ([{"$sort": {"_id": 1}}, _EACH], {}),
    "a $sort and a $group of $first": (
        [{"$sort": {"n": 1, "_id": 1}}, {"$group": {"_id": "$n", "f": {"$first": "$_id"}}}],
        {},
    ),
    "an $unwind and a $group": ([{"$unwind": "$a"}, _EACH], {}),
    "a $redact and a $group": ([_REDACT, _EACH], {"batchSize": 40}),
    "a $group and a $sort": ([_EACH, {"$sort": {"_id": 1}}], {"batchSize": 40}),
    "a $group, a $sort and a $limit": ([_EACH, {"$sort": {"_id": 1}}, {"$limit": 50}], {}),
    "a $group and a $limit": ([_EACH, {"$limit": 50}], {}),
    "a $group and a $skip": ([_EACH, {"$skip": 9}], {"batchSize": 40}),
    "a $sort, a $group, a $project and a $limit": (
        [{"$sort": {"_id": 1}}, _EACH, {"$project": {"k": 1}}, {"$limit": 50}],
        {},
    ),
    "a $group, an $addFields and a $group": ([_EACH, _ADD, _EACH], {}),
    "a $group to few and a $group": ([_AGAIN, _EACH], {}),
    "a $count": ([{"$count": "k"}], {}),
    "a $group and a $count": ([_EACH, {"$count": "k"}], {}),
    "a $redact and a $count": ([_REDACT, {"$count": "k"}], {}),
    "an $unwind and a $count": ([{"$unwind": "$a"}, {"$count": "k"}], {}),
    "a $count and a $count": ([{"$count": "k"}, {"$count": "j"}], {}),
    "a $count and a $limit": ([{"$count": "k"}, {"$limit": 1}], {}),
    "a $group, a $skip and a $match": ([_EACH, {"$skip": 9}, {"$match": {"k": 1}}], {}),
    "an $unwind, a $sort it lets ahead and a $group": (
        [{"$unwind": "$a"}, {"$sort": {"_id": 1}}, _EACH],
        {"batchSize": 40},
    ),
    "a $count and a $group": ([{"$count": "k"}, {"$group": {"_id": "$k"}}], {}),
}

PIPELINES.update(
    {
        f"aggregate grouping after an $addFields, then {label}": (
            _documents(300),
            _pipeline([_MOD, _GROUP_A, *stages], **options),
            _PIPELINE,
        )
        for label, (stages, options) in _REGROUPED.items()
    }
)

_DROP = {"$redact": {"$cond": [{"$eq": ["$y", 1]}, "$$PRUNE", "$$KEEP"]}}

_BY_X = {"$group": {"_id": "$x"}}

_BY_Q = {"$sort": {"q": 1, "_id": 1}}

_Q1 = {"$match": {"q": 1}}

_Q_OVER_0 = {"$match": {"q": {"$gt": 0}}}

_Q_UNDER_2 = {"$match": {"q": {"$lt": 2}}}

#: Stages that drop documents, or make several of one, before a classic
#: `$group`, `$count` or `$sort`, which pulls what they pass on; and
#: `$match`es side by side, which run as one.
_REFILTERED: dict[str, tuple[list, dict[str, Any]]] = {
    "$unwind, $group on its array": ([{"$unwind": "$a"}, {"$group": {"_id": "$a"}}], {}),
    "$unwind, $group": ([{"$unwind": "$a"}, _BY_X], {}),
    "$unwind, $group, batches of 40": ([{"$unwind": "$a"}, _BY_X], {"batchSize": 40}),
    "$unwind, $group, none first": ([{"$unwind": "$a"}, _BY_X], {"batchSize": 0}),
    "$unwind of a missing field, $group": ([{"$unwind": "$zz"}, _BY_X], {}),
    "keeping $unwind, $group": ([_KEEPING, _BY_X], {"batchSize": 40}),
    "two $unwinds, $group": ([{"$unwind": "$a"}, {"$unwind": "$y"}, _BY_X], {}),
    "$unwind, $count": ([{"$unwind": "$a"}, {"$count": "n"}], {}),
    "$unwind, $group, $sort": (
        [{"$unwind": "$a"}, {"$group": {"_id": "$a"}}, {"$sort": {"_id": 1}}],
        {},
    ),
    "$unwind, $group, $sort, $limit": (
        [{"$unwind": "$a"}, _BY_X, {"$sort": {"_id": 1}}, {"$limit": 50}],
        {"batchSize": 20},
    ),
    "$unwind, $group, $redact": (
        [
            {"$unwind": "$a"},
            {"$group": {"_id": "$x", "n": {"$sum": 1}}},
            {"$redact": {"$cond": [{"$eq": ["$n", 1]}, "$$PRUNE", "$$KEEP"]}},
        ],
        {},
    ),
    "$unwind, $group, $group": ([{"$unwind": "$a"}, _BY_X, _EACH], {"batchSize": 40}),
    "$match, $unwind, $group": ([{"$match": {"x": {"$gte": 100}}}, {"$unwind": "$a"}, _BY_X], {}),
    "$unwind, $match on its array, $group": (
        [{"$unwind": "$a"}, {"$match": {"a": 1}}, _BY_X],
        {"batchSize": 40},
    ),
    "$unwind, $match it lets ahead, $group": (
        [{"$unwind": "$a"}, {"$match": {"y": 1}}, _BY_X],
        {},
    ),
    "$addFields, $unwind, $group": ([_MOD, {"$unwind": "$a"}, _BY_X], {}),
    "$unwind, $addFields, $group": ([{"$unwind": "$a"}, _MOD, _BY_X], {}),
    "$project, $unwind, $group": ([{"$project": {"a": 1, "x": 1}}, {"$unwind": "$a"}, _BY_X], {}),
    "$redact, $group": ([_DROP, _BY_X], {"batchSize": 40}),
    "$redact, $count": ([_DROP, {"$count": "n"}], {}),
    "$addFields, $match, $group": ([_MOD, _Q1, _BY_X], {"batchSize": 40}),
    "$addFields, $match, $count": ([_MOD, _Q1, {"$count": "n"}], {}),
    "$unwind, $sort on its array": ([{"$unwind": "$a"}, _BY_A], {}),
    "$unwind, $sort on its array, batches of 40": (
        [{"$unwind": "$a"}, _BY_A],
        {"batchSize": 40},
    ),
    "$unwind, $sort on its array, none first": ([{"$unwind": "$a"}, _BY_A], {"batchSize": 0}),
    "$unwind, $sort on its array, $limit": ([{"$unwind": "$a"}, _BY_A, {"$limit": 50}], {}),
    "$redact, $sort": ([_DROP, {"$sort": {"y": 1, "_id": 1}}], {"batchSize": 40}),
    "$redact, $sort, $limit": ([_DROP, {"$sort": {"y": 1, "_id": 1}}, {"$limit": 50}], {}),
    "$addFields, two $matches, $group": ([_MOD, _Q_OVER_0, _Q_UNDER_2, _BY_X], {"batchSize": 40}),
    "$addFields, three $matches, $count": (
        [_MOD, _Q_OVER_0, _Q_UNDER_2, _Q1, {"$count": "n"}],
        {},
    ),
    "$addFields, two $matches": ([_MOD, _Q_OVER_0, _Q_UNDER_2], {"batchSize": 40}),
    "$addFields, three $matches": ([_MOD, _Q_OVER_0, _Q_UNDER_2, _Q1], {}),
    "$addFields, $match, $sort": ([_MOD, _Q1, _BY_Q], {"batchSize": 40}),
    "$addFields, $match, $sort, $limit": ([_MOD, _Q1, _BY_Q, {"$limit": 10}], {}),
}

PIPELINES.update(
    {
        f"aggregate refiltering before its drain: {label}": (
            _documents(300),
            _pipeline(stages, **options),
            _PIPELINE,
        )
        for label, (stages, options) in _REFILTERED.items()
    }
)


_W1 = WriteConcern(w=1)
_JOURNAL = WriteConcern(w=1, j=True)
_MAJORITY = WriteConcern(w="majority")


def _w1(db: Any) -> Any:
    return db.c.with_options(write_concern=_W1)


def _failing_batch(ids: list[int], ordered: bool) -> Callable[[Any], Any]:
    """An insert of `ids` over `seed`'s twelve, some of them taken: mongod
    inserts the batch again a document at a time after it fails, and checks
    for interrupt at each of those rounds' locks (RM-360)."""

    def op(db: Any) -> None:
        with contextlib.suppress(BulkWriteError):
            db.c.insert_many([{"_id": i} for i in ids], ordered=ordered)

    return op


#: Writes on a member of a replica set: the driver's own (retryable, the
#: implicit `majority`), and the shapes each part of the count turns on.
WRITES: dict[str, tuple[Callable[[Any], Any], Callable[[Any], Any], tuple[str, ...]]] = {
    "insert": (seed, lambda d: d.c.insert_one({"_id": 100}), ("insert",)),
    "insert of several": (
        seed,
        lambda d: d.c.insert_many([{"_id": 100 + n} for n in range(5)]),
        ("insert",),
    ),
    "ordered insert batch failing at [1, 100]": (
        seed,
        _failing_batch([1, 100], ordered=True),
        ("insert",),
    ),
    "ordered insert batch failing at [100, 1]": (
        seed,
        _failing_batch([100, 1], ordered=True),
        ("insert",),
    ),
    "ordered insert batch failing at [100, 1, 101]": (
        seed,
        _failing_batch([100, 1, 101], ordered=True),
        ("insert",),
    ),
    "ordered insert batch failing at [100, 101, 1]": (
        seed,
        _failing_batch([100, 101, 1], ordered=True),
        ("insert",),
    ),
    "ordered insert batch failing at [100, 1, 2, 101, 3]": (
        seed,
        _failing_batch([100, 1, 2, 101, 3], ordered=True),
        ("insert",),
    ),
    "unordered insert batch failing at [1, 100]": (
        seed,
        _failing_batch([1, 100], ordered=False),
        ("insert",),
    ),
    "unordered insert batch failing at [100, 1]": (
        seed,
        _failing_batch([100, 1], ordered=False),
        ("insert",),
    ),
    "unordered insert batch failing at [100, 1, 101]": (
        seed,
        _failing_batch([100, 1, 101], ordered=False),
        ("insert",),
    ),
    "unordered insert batch failing at [100, 101, 1]": (
        seed,
        _failing_batch([100, 101, 1], ordered=False),
        ("insert",),
    ),
    "unordered insert batch failing at [100, 1, 2, 101, 3]": (
        seed,
        _failing_batch([100, 1, 2, 101, 3], ordered=False),
        ("insert",),
    ),
    "insert, w: 1": (seed, lambda d: _w1(d).insert_one({"_id": 100}), ("insert",)),
    "insert, j": (
        seed,
        lambda d: d.c.with_options(write_concern=_JOURNAL).insert_one({"_id": 100}),
        ("insert",),
    ),
    "insert of a duplicate key": (seed, lambda d: d.c.insert_one({"_id": 1}), ("insert",)),
    "insert of a duplicate key, w: 1": (
        seed,
        lambda d: _w1(d).insert_one({"_id": 1}),
        ("insert",),
    ),
    "insert not retryable": (
        seed,
        lambda d: d.command({"insert": "c", "documents": [{"_id": 100}]}),
        ("insert",),
    ),
    "insert not retryable, w: 1": (
        seed,
        lambda d: d.command({"insert": "c", "documents": [{"_id": 100}], "writeConcern": {"w": 1}}),
        ("insert",),
    ),
    "update": (seed, lambda d: d.c.update_one({"_id": 1}, {"$set": {"q": 1}}), ("update",)),
    "update, w: 1": (
        seed,
        lambda d: _w1(d).update_one({"_id": 1}, {"$set": {"q": 1}}),
        ("update",),
    ),
    "update, majority": (
        seed,
        lambda d: d.c.with_options(write_concern=_MAJORITY).update_one(
            {"_id": 1}, {"$set": {"q": 1}}
        ),
        ("update",),
    ),
    "update through an index": (
        seed,
        lambda d: d.c.update_one({"x": 1}, {"$set": {"q": 1}}),
        ("update",),
    ),
    "update matching nothing": (
        seed,
        lambda d: d.c.update_one({"_id": 99}, {"$set": {"q": 1}}),
        ("update",),
    ),
    "update matching nothing, w: 1": (
        seed,
        lambda d: _w1(d).update_one({"_id": 99}, {"$set": {"q": 1}}),
        ("update",),
    ),
    "update matching nothing, j": (
        seed,
        lambda d: d.c.with_options(write_concern=_JOURNAL).update_one(
            {"_id": 99}, {"$set": {"q": 1}}
        ),
        ("update",),
    ),
    "update changing nothing": (
        seed,
        lambda d: d.c.update_one({"_id": 1}, {"$set": {"x": 1}}),
        ("update",),
    ),
    "upsert": (
        seed,
        lambda d: d.c.update_one({"_id": 99}, {"$set": {"q": 1}}, upsert=True),
        ("update",),
    ),
    "update of many": (seed, lambda d: d.c.update_many({"z": 1}, {"$set": {"q": 1}}), ("update",)),
    "update of many, w: 1": (
        seed,
        lambda d: _w1(d).update_many({"z": 1}, {"$set": {"q": 1}}),
        ("update",),
    ),
    "update not retryable, matching nothing": (
        seed,
        lambda d: d.command(
            {"update": "c", "updates": [{"q": {"_id": 99}, "u": {"$set": {"q": 1}}}]}
        ),
        ("update",),
    ),
    "replace": (seed, lambda d: d.c.replace_one({"_id": 1}, {"a": 1}), ("update",)),
    "delete": (seed, lambda d: d.c.delete_one({"_id": 1}), ("delete",)),
    "delete, w: 1": (seed, lambda d: _w1(d).delete_one({"_id": 1}), ("delete",)),
    "delete matching nothing": (seed, lambda d: d.c.delete_one({"_id": 99}), ("delete",)),
    "delete of many": (seed, lambda d: d.c.delete_many({"z": 1}), ("delete",)),
    "delete of many, w: 1": (seed, lambda d: _w1(d).delete_many({"z": 1}), ("delete",)),
}


#: The stages after the `$sort` in `test_a_sort_after_a_group_is_counted_once`.
_SORTED: dict[str, list] = {
    "alone": [],
    "then a $skip": [{"$skip": 9}],
    "then a $skip and a $match": [{"$skip": 9}, {"$match": {"n": {"$ne": 2}}}],
    "then an $unwind": [{"$unwind": "$a"}],
}


def _counts(
    client: Any, is_mongod: bool, scenario: tuple[Any, Any, tuple[str, ...]]
) -> list[tuple[str, Any, Any]]:
    setup, op, commands = scenario
    with no_timed_yields(client):
        lines, _ = logged(client, is_mongod, setup, op)
    out = []
    for _, attr in lines:
        name = next(iter(attr.get("command", {})), "")
        if name in commands:
            out.append((name, attr.get("numInterruptChecks"), attr.get("numYields")))
    return out


@pytest.mark.parametrize("label", list(PIPELINES))
def test_a_pipeline_line_counts_mongods_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """Every line of the aggregate and its getMores, and their `locks`: a
    cursor stage's buffer takes the global IS each time it fills, and a
    getMore that fills none takes no lock (measured 8.2.11, 2026-11-12)."""
    scenario = PIPELINES[label]
    setup, op, commands = scenario

    def answer(client: Any, is_mongod: bool, order: int = 0) -> list:
        with no_timed_yields(client):
            lines, _ = logged(client, is_mongod, _in_order(setup, order), op)
        return [
            (
                next(iter(attr["command"])),
                attr.get("numInterruptChecks"),
                attr.get("numYields"),
                attr.get("locks", {}).get("Global"),
            )
            for _, attr in lines
            if next(iter(attr.get("command", {})), "") in commands
        ]

    ours = answer(rust_mongo, False)
    # A classic `$group` hands its groups on in its hash table's order, and
    # mongod's differs from run to run, within one process too (8.2.12 on
    # Linux, 2026-11-29: the first twelve `_id`s of `[$addFields, $group by
    # x, {$limit: 200}, {$match: {n: {$ne: 2}}}]` differed in most of twelve
    # runs over four processes). Where a later `$match` drops groups, which
    # batch each drop lands in follows that order: those twelve runs gave
    # that pipeline's getMores 3, 4, ... ten times and 4, 3, ... twice
    # (snapshot PR #3246 drew the second). So both are measured again, a
    # bounded number of times, until they share an answer. This server hands
    # its groups on in the order it first saw them, so each time the
    # documents go in in another order, the same on both servers: drawing
    # mongod alone against our one order missed it 30 times over, twice
    # (RM-1081, RM-10035). A pipeline whose order cannot move gives one
    # answer every time, so it is held to that one, and a miscount of ours
    # moves every answer we give.
    ours_drawn, drawn = [ours], []
    for order in range(_DRAWS):
        theirs = answer(mongod_rs, True, order)
        assert theirs, f"{label}: mongod wrote no line"
        assert all(n is not None for _, n, _, _ in theirs), theirs
        drawn.append(theirs)
        if order:
            ours_drawn.append(answer(rust_mongo, False, order))
        if any(o in drawn for o in ours_drawn):
            return
    raise AssertionError(f"{label}: in {_DRAWS} runs ours gave {ours_drawn}, mongod {drawn}")


def _in_order(setup: Callable[[Any], Any], order: int) -> Callable[[Any], Any]:
    """`setup`, its documents then put in again in the shuffle `order` names
    (0: as they were)."""
    if not order:
        return setup

    def shuffled(db: Any) -> None:
        setup(db)
        documents = list(db.c.find())
        random.Random(order).shuffle(documents)
        db.c.delete_many({})
        db.c.insert_many(documents)

    return shuffled


#: How many times a pipeline is run on mongod before ours is held not to be
#: one of its answers (`test_a_pipeline_line_counts_mongods_interrupt_checks`).
#: Two answers can be nearly even: the `$unwind` pipeline's gave ours 27 times
#: of 60 (8.2.11 on macOS, 2026-11-30; the longest run without it was 4 of 360
#: more), so eight draws all missed it about once in 120 runs, and did.
_DRAWS = 30


@pytest.mark.parametrize("label", list(SCENARIOS))
def test_a_line_counts_mongods_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    scenario = SCENARIOS[label]
    theirs = _counts(mongod_rs, True, scenario)
    ours = _counts(rust_mongo, False, scenario)
    assert theirs, f"{label}: mongod wrote no line"
    assert all(n is not None for _, n, _ in theirs), theirs
    assert ours == theirs, f"{label}: ours {ours}, mongod {theirs}"


#: How many of mongod's runs a write's count is looked for in. Each wait a
#: write's write concern makes -- the oplog's holes, the `j` journal flush,
#: the `majority` commit point -- is a race inside mongod. Each waits on a
#: future (`JournalFlusher::waitForJournalFlush`, `awaitReplication`'s
#: `_futureGetNoThrowWithDeadline`), and a future already finished returns
#: without a check: `_startWaitingForReplication` hands back a ready one
#: when the commit point is there already, and `SharedStateBase::wait`
#: (8.2.12 `future_impl.h`) returns early on a finished state. A future
#: that finishes while it is being waited on skips only the wake's check.
#: So mongod counts the wait's two checks, one or none, by which thread won.
#: macOS mongod 8.2.11, whose journal sync takes 4-8 ms, waited every time
#: (25 runs of each write, 2026-11-09). Linux mongod 8.2.12 in CI did not,
#: twice in a day: 17 against 19 for `update matching nothing, j`, 18
#: against 19 for `insert of several`. This server flushes and advances
#: its commit point on the request thread, so it always counts the branch
#: that waited, which is one of mongod's answers.
MONGOD_RUNS = 5


@pytest.mark.parametrize("label", list(WRITES))
def test_a_write_line_counts_mongods_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    scenario = WRITES[label]
    theirs = _counts(mongod_rs, True, scenario)
    ours = _counts(rust_mongo, False, scenario)
    assert theirs, f"{label}: mongod wrote no line"
    assert all(n is not None for _, n, _ in theirs), theirs
    seen = [theirs]
    while ours != seen[-1] and len(seen) < MONGOD_RUNS:
        seen.append(_counts(mongod_rs, True, scenario))
    assert ours in seen, f"{label}: ours {ours}, mongod's runs {seen}"


@pytest.mark.parametrize("stages", list(_SORTED), ids=lambda s: s)
def test_a_sort_after_a_group_is_counted_once(rust_mongo: Any, mongod_rs: Any, stages: str) -> None:
    """`metrics.query.sort` for a `$sort` after a classic `$group`, whose
    later stages' ticks are counted: counting them split the pipeline after
    the `$group`, which sized its groups as documents read (134,100 bytes
    to mongod 8.2.11's 247,800), and ran the `$sort` again for each
    `$match` (1,800 keys to 600; measured 2026-11-30)."""

    def sorted_by(client: Any) -> dict:
        db = client[fresh("sortonce")]
        _documents(300)(db)

        def metrics() -> dict:
            return client.admin.command("serverStatus")["metrics"]["query"]["sort"]

        before = metrics()
        list(db.c.aggregate([_MOD, _GROUP_A, {"$sort": {"n": 1, "_id": 1}}, *_SORTED[stages]]))
        after = metrics()
        client.drop_database(db.name)
        return {k: after[k] - before[k] for k in ("totalBytesSorted", "totalKeysSorted")}

    theirs = sorted_by(mongod_rs)
    assert theirs["totalKeysSorted"] > 0
    assert sorted_by(rust_mongo) == theirs


def test_the_yield_period_is_a_parameter(rust_mongo: Any) -> None:
    """mongod's `internalQueryExecYieldPeriodMS` (default 10, at least 0)
    sets how long a plan executor runs between yields; this server's
    executors keep it."""
    admin = rust_mongo.admin
    assert (
        admin.command("getParameter", 1, internalQueryExecYieldPeriodMS=1)[
            "internalQueryExecYieldPeriodMS"
        ]
        == 10
    )
    was = admin.command("setParameter", 1, internalQueryExecYieldPeriodMS=25)["was"]
    try:
        assert was == 10
        got = admin.command("getParameter", 1, internalQueryExecYieldPeriodMS=1)
        assert got["internalQueryExecYieldPeriodMS"] == 25
    finally:
        admin.command("setParameter", 1, internalQueryExecYieldPeriodMS=was)
