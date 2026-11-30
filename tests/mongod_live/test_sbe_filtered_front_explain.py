"""`explain` of a pushed-down `$group` or `$count` behind a filtered, paged
collection scan, and of `count` on a view (RM-072).

mongod 8.2.11 explains `count` on a view as the aggregate it runs -- the
view's pipeline, the count's own query, skip and limit, then `$count` --
and pushes that `$count` (a `$group` of `{$sum: 1}` and a `$project`) into
SBE behind the query: a `filter` stage of `traverseF` programs over the
scan, and `limit` / `limitskip` stages. The whole reply is compared, slot
program text included, with each server's collection UUID replaced by a
placeholder; timings are not compared.
"""

from __future__ import annotations

from typing import Any

import pytest
from bson import Code, Decimal128, Int64, MaxKey, MinKey
from bson.regex import Regex

from tests.backlog.opdebug import no_timed_yields
from tests.mongod_live.conftest import same
from tests.mongod_live.test_sbe_group_explain import strip

DB = "live_sbe_front"

DOCS = (
    [{"a": i, "b": i % 3, "s": str(i), "t": i % 2 == 0, "d": {"e": i}} for i in range(40)]
    + [{"a": [1, 7]}, {"a": [[5]]}, {"x": 1}, {"a": float("nan")}, {"a": "str"}]
    + [{"a": None}, {"d": [{"e": 3}, {"e": 50}]}]
    + [{"d": 5}, {"d": {"e": None}}, {"d": [1, {"e": None}]}, {"d": {"e": {"f": None}}}]
    + [{"a": MinKey()}, {"a": MaxKey()}, {"d": {"e": {"f": [1]}}}, {"d": [{"e": [2]}]}]
    # What a `$mod` truncates, and what it cannot read as an int64.
    + [{"m": v} for v in (2.7, -5.5, -0.5, 1e300, 9.2e18, 2.0**63, float("nan"), float("inf"))]
    + [{"m": v} for v in (Int64(2**53 + 1), Int64(-(2**63)), -5, True, None, "s", [1, 2.5], [[2]])]
    + [{"m": Decimal128(v)} for v in ("4.9", "-5.5", "1E+400", "NaN", "9223372036854775807.5")]
    # What a `$regex` matches: strings, and the regex itself.
    + [{"r": v} for v in ("xab", "XAB", "x\nab\n", "", "caf\u00e9", Regex("ab"), Regex("ab", "i"))]
    + [{"r": v} for v in (Code("ab"), ["q", "ab"], [["ab"]], None, 3, {"f": "ab"}, [{"f": "ab"}])]
)

COUNT = {"$count": "n"}

SELF_JOIN = {"$lookup": {"from": "c", "localField": "b", "foreignField": "s", "as": "o"}}

PIPELINES = [
    [COUNT],
    [{"$match": {"a": 2}}, COUNT],
    [{"$match": {"a": {"$gt": 1}}}, COUNT],
    [{"$match": {"a": {"$gte": -1}}}, COUNT],
    [{"$match": {"a": {"$lt": 1}}}, COUNT],
    [{"$match": {"a": {"$lte": 2.5}}}, COUNT],
    [{"$match": {"a": {"$gt": 1, "$lt": 30}}}, COUNT],
    [{"$match": {"a": {"$gt": 1}, "b": {"$lt": 2}, "s": {"$gt": "1"}}}, COUNT],
    [{"$match": {"s": "3"}}, COUNT],
    [{"$match": {"t": True}}, COUNT],
    [{"$match": {"d.e": {"$gt": 4}}}, COUNT],
    [{"$match": {"a": {"$gt": 1}}}, {"$limit": 2}, COUNT],
    [{"$match": {"a": {"$gt": 1}}}, {"$skip": 3}, COUNT],
    [{"$match": {"a": {"$gt": 1}}}, {"$skip": 3}, {"$limit": 5}, COUNT],
    [{"$limit": 5}, {"$skip": 1}, COUNT],
    [{"$limit": 100}, COUNT],
    [{"$match": {"a": {"$gt": 1}}}, {"$group": {"_id": "$b", "n": {"$sum": "$a"}}}],
    [{"$match": {"a": {"$gt": 1}}}, {"$group": {"_id": "$d.e"}}],
    [{"$match": {"a": {"$gt": 1}}}, {"$group": {"_id": None, "n": {"$sum": 1}}}],
    [{"$match": {"a": {"$gt": 1}}}, {"$limit": 2}, {"$group": {"_id": "$$ROOT"}}],
    [{"$match": {"a": {"$gte": 5}}}, {"$group": {"_id": None, "n": {"$sum": 1}}}, {"$limit": 1}],
    # RM-071 (2026-11-14): `typeMatch`, `isMember` and `!` filters.
    [{"$match": {"a": None}}, COUNT],
    [{"$match": {"a": {"$ne": None}}}, COUNT],
    [{"$match": {"a": {"$in": [1, 2, "str"]}}}, COUNT],
    [{"$match": {"a": {"$ne": 2}}}, COUNT],
    [{"$match": {"a": {"$ne": 2}, "b": {"$gt": 0}}}, {"$group": {"_id": "$b"}}],
    # RM-071 (2026-11-27): an `$in` holding null folds the value to null.
    [{"$match": {"a": {"$in": [None, 1]}}}, COUNT],
    [{"$match": {"a": {"$in": [2, None, "str"]}, "b": {"$gt": 0}}}, {"$group": {"_id": "$b"}}],
    # RM-071 (2026-11-28): `$exists` on one field is `exists(s)` of its slot.
    [{"$match": {"x": {"$exists": True}}}, COUNT],
    [{"$match": {"x": {"$exists": False}}}, COUNT],
    [{"$match": {"a": {"$in": [1, 2]}, "x": {"$exists": False}}}, COUNT],
    [{"$match": {"a": {"$gt": 2}, "d": {"$exists": True}}}, {"$group": {"_id": "$b"}}],
    # RM-071 (2026-11-28): a dotted null test guards each level.
    [{"$match": {"d.e": None}}, COUNT],
    [{"$match": {"d.e": {"$ne": None}}}, COUNT],
    [{"$match": {"d.e.f": None}}, COUNT],
    [{"$match": {"a": {"$gt": 1}, "d.e": None}}, {"$group": {"_id": "$b"}}],
    # RM-071 (2026-11-28): a $nin is the $in negated.
    [{"$match": {"a": {"$nin": [1, 2]}}}, COUNT],
    [{"$match": {"a": {"$nin": [1, None]}}}, COUNT],
    [{"$match": {"d.e": {"$nin": [1, 2]}}}, COUNT],
    [{"$match": {"a": {"$nin": [1, 2]}, "b": {"$gt": 0}}}, COUNT],
    # RM-071 (2026-11-28): a dotted $in holding null guards each level too.
    [{"$match": {"d.e": {"$in": [None, 1]}}}, COUNT],
    [{"$match": {"d.e.f": {"$in": [None, 2]}}}, COUNT],
    [{"$match": {"a": {"$gt": 0}, "d.e": {"$in": [None, 1]}}}, COUNT],
    # RM-071 (2026-11-28): a dotted `$exists` traverses the levels above.
    [{"$match": {"d.e": {"$exists": True}}}, COUNT],
    [{"$match": {"d.e": {"$exists": False}}}, COUNT],
    [{"$match": {"d.e.f": {"$exists": True}}}, COUNT],
    [{"$match": {"a": {"$gt": 1}, "d.e": {"$exists": True}}}, {"$group": {"_id": "$b"}}],
    # RM-071 (2026-11-28): a group that reads fields behind paging: the
    # dependency projection between the skip and the limit, and `mod`.
    [{"$match": {"a": {"$gt": 1}}}, {"$limit": 2}, {"$group": {"_id": "$b"}}],
    [{"$match": {"a": {"$gt": 1}}}, {"$skip": 1}, {"$group": {"_id": "$b", "s": {"$avg": "$a"}}}],
    [
        {"$match": {"a": {"$gt": 1}}},
        {"$skip": 1},
        {"$limit": 2},
        {"$group": {"_id": "$b", "s": {"$sum": "$a"}}},
    ],
    [{"$limit": 3}, {"$group": {"_id": {"x": "$b", "y": "$a"}, "p": {"$push": "$a"}}}],
    [{"$limit": 4}, {"$group": {"_id": None, "f": {"$first": "$a"}, "l": {"$last": "$b"}}}],
    [
        {"$match": {"a": {"$in": [1, 2, 5]}}},
        {"$limit": 2},
        {"$group": {"_id": "$b", "s": {"$addToSet": "$a"}}},
    ],
    [
        {"$match": {"b": {"$gte": 1}}},
        {"$skip": 2},
        {"$limit": 5},
        {"$group": {"_id": {"$mod": ["$a", 2]}, "n": {"$sum": 1}}},
    ],
    [{"$match": {"b": {"$gte": 0}}}, {"$group": {"_id": {"$mod": ["$a", 3]}, "n": {"$sum": 1}}}],
    # RM-071 (2026-11-29): a top-level `$or`, right-nested `||`s.
    [{"$match": {"$or": [{"a": 2}, {"b": 1}]}}, COUNT],
    [{"$match": {"$or": [{"a": {"$gt": 30}}, {"d.e": 3}, {"s": "4"}]}}, COUNT],
    [{"$match": {"$or": [{"a": None}, {"b": {"$ne": 1}}]}}, {"$group": {"_id": "$b"}}],
    [{"$match": {"$or": [{"a": {"$exists": False}}, {"t": True}]}}, {"$limit": 3}, COUNT],
    # RM-071 (2026-11-29): an `$or` holding an `$in` or a `$nin`.
    [{"$match": {"$or": [{"a": {"$in": [1, 2, "str"]}}, {"b": 1}]}}, COUNT],
    [{"$match": {"$or": [{"a": {"$in": [None, 3]}}, {"d.e": {"$gt": 30}}]}}, COUNT],
    [{"$match": {"$or": [{"a": {"$nin": [1, 2]}}, {"b": 0}]}}, {"$group": {"_id": "$b"}}],
    [{"$match": {"$or": [{"a": {"$in": [5, 6]}}, {"s": {"$in": ["7", "8"]}}]}}, COUNT],
    # RM-071 (2026-11-29): an `$and` and an `$or` nested in each other.
    [{"$match": {"$or": [{"a": {"$gt": 30}}, {"b": 1, "s": "4"}]}}, COUNT],
    [{"$match": {"a": {"$gt": 3}, "$or": [{"b": 1}, {"s": "4"}]}}, COUNT],
    [
        {"$match": {"$or": [{"a": 1}, {"$and": [{"s": "x"}, {"$or": [{"a": 3}, {"d.e": 4}]}]}]}},
        COUNT,
    ],
    [
        {"$match": {"$or": [{"b": 2}, {"a": {"$in": [1, 2]}, "s": {"$ne": "1"}}]}},
        {"$group": {"_id": "$b"}},
    ],
    # RM-071 (2026-11-30): a `$nor`, and a `$not` of any comparison.
    [{"$match": {"a": {"$not": {"$gt": 2}}}}, COUNT],
    [{"$match": {"d.e": {"$not": {"$lte": 2}}}}, COUNT],
    [{"$match": {"a": {"$not": {"$gt": 2, "$lt": 9}}}}, COUNT],
    [{"$match": {"$nor": [{"a": 1}]}}, COUNT],
    [{"$match": {"$nor": [{"a": 1}, {"b": 2}]}}, COUNT],
    [{"$match": {"$nor": [{"a": {"$gt": 1}}, {"d.e": 3}], "s": {"$gt": "1"}}}, COUNT],
    [{"$match": {"$nor": [{"a": 1, "b": 2}]}}, {"$group": {"_id": "$b"}}],
    [{"$match": {"$nor": [{"a": 1, "b": 1}, {"s": "3"}]}}, {"$limit": 3}, COUNT],
    [{"$match": {"$nor": [{"a": {"$ne": 1}}, {"b": {"$exists": False}}]}}, COUNT],
    [{"$match": {"$nor": [{"d.e": None}, {"b": 1}]}}, COUNT],
    [{"$match": {"$nor": [{"d.e": {"$exists": True}}, {"a": None}]}}, COUNT],
    [{"$match": {"$or": [{"a": 3}, {"$nor": [{"b": 1}, {"s": "2"}]}]}}, COUNT],
    [{"$match": {"$nor": [{"$nor": [{"a": 1}, {"b": 2}]}, {"s": "3"}]}}, COUNT],
    # ... around an `$in`, whose list is told by its values.
    [{"$match": {"$nor": [{"a": {"$in": [2, 1]}}, {"b": 1}]}}, COUNT],
    [{"$match": {"$nor": [{"a": {"$nin": [2, 1]}}, {"b": 1}]}}, COUNT],
    [{"$match": {"$nor": [{"a": {"$in": [2, 1]}}]}}, COUNT],
    [{"$match": {"a": {"$not": {"$in": [2, 1]}}}}, COUNT],
    [{"$match": {"a": {"$nin": [1, 2]}, "$nor": [{"a": {"$in": [3, 4]}}, {"b": 1}]}}, COUNT],
    # RM-071 (2026-11-30): a `$type`, and a `$size`, whose last field is
    # read whole, as that of a `$type` taking arrays is.
    [{"$match": {"a": {"$type": "int"}}}, COUNT],
    [{"$match": {"a": {"$type": ["number", "string"]}}}, COUNT],
    [{"$match": {"a": {"$type": [16.0, 16, "number"]}}}, COUNT],
    [{"$match": {"a": {"$type": "array"}}}, COUNT],
    [{"$match": {"a": {"$type": ["int", "array"]}}}, {"$group": {"_id": "$b"}}],
    [{"$match": {"a": {"$type": ["minKey", "maxKey"]}}}, COUNT],
    [{"$match": {"a": {"$type": "minKey"}}}, COUNT],
    [{"$match": {"a": {"$not": {"$type": "int"}}}}, COUNT],
    [{"$match": {"a": {"$not": {"$type": ["array", "null"]}}}}, COUNT],
    [{"$match": {"d.e": {"$type": "int"}}}, COUNT],
    [{"$match": {"d.e.f": {"$type": "array"}}}, COUNT],
    [{"$match": {"a": {"$size": 2}}}, COUNT],
    [{"$match": {"a": {"$size": 1.0}}}, COUNT],
    [{"$match": {"a": {"$not": {"$size": 2}}}}, COUNT],
    [{"$match": {"d.e": {"$size": 1}}}, COUNT],
    [{"$match": {"d.e.f": {"$size": 1}, "b": {"$gt": 0}}}, COUNT],
    [{"$match": {"a": {"$type": "array", "$size": 1}}}, {"$limit": 1}, COUNT],
    [{"$match": {"$or": [{"a": {"$size": 1}}, {"d.e": {"$type": 4}}, {"b": 1}]}}, COUNT],
    [{"$match": {"$nor": [{"a": {"$size": 1}}, {"a": {"$type": "int"}}]}}, COUNT],
    # ... and the frames they leave a `$lookup`'s local key.
    [{"$match": {"a": {"$type": "int"}}}, SELF_JOIN],
    [{"$match": {"a": {"$size": 2}}}, SELF_JOIN],
    [{"$match": {"d.e": {"$type": "array"}}}, SELF_JOIN],
    # RM-071 (2026-11-30): a `$mod`, of the value truncated to an int64.
    [{"$match": {"a": {"$mod": [2, 1]}}}, COUNT],
    [{"$match": {"a": {"$mod": [2.9, 1.9]}}}, {"$group": {"_id": "$b"}}],
    [{"$match": {"a": {"$mod": [-2, -1]}}}, COUNT],
    [{"$match": {"m": {"$mod": [-1, 0]}}}, COUNT],
    [{"$match": {"m": {"$mod": [3, -2]}}}, COUNT],
    [{"$match": {"m": {"$mod": [1, 0]}}}, {"$group": {"_id": "$m"}}],
    [{"$match": {"m": {"$mod": [Decimal128("3"), Decimal128("1")]}}}, COUNT],
    [{"$match": {"m": {"$mod": [Decimal128("9007199254740993.5"), 0]}}}, COUNT],
    [{"$match": {"m": {"$mod": [Int64(2**40), 3]}}}, COUNT],
    [{"$match": {"m": {"$not": {"$mod": [2, 0]}}}}, COUNT],
    [{"$match": {"d.e": {"$mod": [2, 1]}}}, COUNT],
    [{"$match": {"d.e.f": {"$not": {"$mod": [2, 1]}}}}, COUNT],
    [{"$match": {"a": {"$mod": [2, 1], "$gt": 0}}}, {"$limit": 2}, COUNT],
    [{"$match": {"$or": [{"a": {"$mod": [2, 1]}}, {"d.e": {"$mod": [2, 0]}}, {"b": 1}]}}, COUNT],
    [{"$match": {"$nor": [{"a": {"$mod": [2, 1]}}, {"b": {"$mod": [2, 0]}}]}}, COUNT],
    [{"$match": {"a": {"$mod": [2, 1]}}}, SELF_JOIN],
    [{"$match": {"d.e": {"$mod": [2, 1]}}}, SELF_JOIN],
    # RM-071 (2026-11-30): a `$regex`, or the regex itself.
    [{"$match": {"r": Regex("ab")}}, COUNT],
    [{"$match": {"r": Regex("^x.*AB$", "is")}}, COUNT],
    [{"$match": {"r": Regex("^ab", "m")}}, {"$group": {"_id": "$r"}}],
    [{"$match": {"r": Regex("")}}, COUNT],
    [{"$match": {"r": Regex("f.$")}}, COUNT],
    [{"$match": {"r": Regex('a\nb\t"/\\d')}}, COUNT],
    [{"$match": {"r": {"$regex": "a b", "$options": "xsu"}}}, COUNT],
    [{"$match": {"r": {"$regex": "ab", "$options": ""}}}, COUNT],
    [{"$match": {"r": {"$regex": Regex("ab", "i")}}}, COUNT],
    [{"$match": {"r": {"$regex": Regex("ab"), "$options": "i"}}}, COUNT],
    [{"$match": {"r": {"$not": Regex("ab", "i")}}}, COUNT],
    [{"$match": {"r": {"$not": {"$regex": "ab", "$options": ""}}}}, COUNT],
    [{"$match": {"r": {"$in": [Regex("ab")]}}}, COUNT],
    [{"$match": {"r": {"$nin": [Regex("ab", "i")]}}}, COUNT],
    [{"$match": {"r.f": Regex("ab")}}, COUNT],
    [{"$match": {"r.f": {"$not": Regex("(?=a)ab")}}}, COUNT],
    [{"$match": {"r": {"$regex": "ab", "$gt": "a"}}}, {"$limit": 1}, COUNT],
    [{"$match": {"$or": [{"r": Regex("ab")}, {"a": 1}]}}, COUNT],
    [{"$match": {"$nor": [{"r": Regex("ab")}, {"r.f": Regex("a")}]}}, COUNT],
    [{"$match": {"r": Regex("ab")}}, SELF_JOIN],
    [{"$match": {"r.f": Regex("ab")}}, SELF_JOIN],
]


def _uuid(db: Any, coll: str) -> str:
    raw = next(c for c in db.list_collections() if c["name"] == coll)["info"]["uuid"]
    return str(raw.as_uuid() if hasattr(raw, "as_uuid") else raw)


def _setup(client: Any) -> Any:
    db = client[DB]
    if "c" not in db.list_collection_names():
        db.c.insert_many([dict(d) for d in DOCS])
        db.command("create", "v", viewOn="c", pipeline=[{"$match": {"a": {"$gt": 1}}}])
        db.command("create", "v2", viewOn="c", pipeline=[])
        db.command("create", "vv", viewOn="v", pipeline=[{"$match": {"b": {"$lt": 2}}}])
        db.command("create", "nv", viewOn="nope", pipeline=[{"$match": {"a": 1}}])
    return db


def _explain(client: Any, cmd: dict, verbosity: str) -> Any:
    db = _setup(client)
    # Warm: the reply is compared from a second run. Time-based yields are
    # off: under CI load either server can yield once more (`saveState` /
    # `restoreState` 3/2 against 2/1, PG snapshot PR #2732, 2026-11-14), and
    # the stages' counts are compared, not the machine's speed.
    with no_timed_yields(client):
        db.command("explain", cmd, verbosity=verbosity)
        reply = db.command("explain", cmd, verbosity=verbosity)
    return strip(reply, _uuid(db, "c"))


VERBOSITIES = ["queryPlanner", "executionStats", "allPlansExecution"]


@pytest.mark.parametrize("verbosity", VERBOSITIES)
@pytest.mark.parametrize("pipeline", PIPELINES, ids=[str(p) for p in PIPELINES])
def test_filtered_front_explain_matches_mongod(
    rust_mongo: Any, mongod: Any, pipeline: list, verbosity: str
) -> None:
    cmd = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
    same(_explain(rust_mongo, cmd, verbosity), _explain(mongod, cmd, verbosity))


COUNTS = [
    {"count": "v"},
    {"count": "v2"},
    {"count": "vv"},
    {"count": "v", "query": {"a": {"$lt": 30}}},
    {"count": "v", "limit": 2},
    {"count": "v", "skip": 3},
    {"count": "v", "skip": 3, "limit": 5},
    {"count": "v", "limit": 100},
    {"count": "nv"},
    {"aggregate": "v", "pipeline": [COUNT], "cursor": {}},
    {"aggregate": "nope", "pipeline": [COUNT], "cursor": {}},
]


@pytest.mark.parametrize("verbosity", VERBOSITIES)
@pytest.mark.parametrize("cmd", COUNTS, ids=[str(c) for c in COUNTS])
def test_count_on_a_view_explain_matches_mongod(
    rust_mongo: Any, mongod: Any, cmd: dict, verbosity: str
) -> None:
    """`count` on a view is the slot-based plan of the aggregate it runs;
    over a view of no collection, the EOF plan under a `$cursor`."""
    same(_explain(rust_mongo, cmd, verbosity), _explain(mongod, cmd, verbosity))
