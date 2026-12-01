"""A clustered scan under a collation that is not the table's (RM-915).

mongod bounds an `_id` comparison by the operand's whole type when the
operand holds a string at any depth, and by the operand itself otherwise; an
`$in` spans what its members bound, and an `$expr` comparison to such an
operand bounds nothing. The scan returns a sort on `_id` only when some `_id`
clause is bounded by a value no collation orders. Measured on mongod 8.2.11
(2026-12-01): plans, what they examined, and the documents and their order.
"""

from __future__ import annotations

import uuid
from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_clustered_scan_plans import _tree

_EN = {"locale": "en", "strength": 2}
_IDS: list[Any] = [1, 2, 3, "a", "B", "b", "c", {"a": 1}, {"a": 2}, {"a": "x"}, {}, "", True]
_OPERANDS: list[Any] = ["a", "B", "", {"a": 1}, {}, [1], ["a"], [], 2, True]
_FILTERS: list[dict] = [
    {"_id": {op: v}} for v in _OPERANDS for op in ("$eq", "$gt", "$gte", "$lt", "$lte")
] + [
    {"_id": {"$in": ["a", "c"]}},
    {"_id": {"$in": ["k", 2]}},
    {"_id": {"$in": ["a", {"a": 1}]}},
    # Not the first and last member: the first one's own bound is the higher.
    {"_id": {"$in": [{"a": 1}, {"a": "x"}]}},
    {"_id": {"$in": [1, "a", True]}},
    {"_id": {"$in": ["a", ["b"]]}},
    {"_id": {"$eq": {"a": [1, {"b": "s"}]}}},
    {"_id": {"$gt": "a", "$lt": "c"}},
    {"_id": {"$gt": 1, "$lt": "c"}},
    {"_id": {"$gt": "a"}, "x": None},
    {"$expr": {"$gt": ["$_id", "a"]}},
    {"$expr": {"$gt": ["$_id", 2]}},
    {"$expr": {"$eq": ["$_id", {"$literal": {"a": 1}}]}},
    {},
    {"x": None},
]


def _seed(client: Any) -> Any:
    db = client[f"cc_{uuid.uuid4().hex[:12]}"]
    spec = {"key": {"_id": 1}, "unique": True}
    db.create_collection("plain", clusteredIndex=spec)
    db.create_collection("fr", clusteredIndex=spec, collation={"locale": "fr"})
    for name in ("plain", "fr"):
        db[name].insert_many([{"_id": i} for i in _IDS])
    return db


def _read(db: Any, coll: str, fields: dict) -> dict:
    find = {"find": coll, **fields}
    e = db.command({"explain": find, "verbosity": "executionStats"})
    return {
        "find": find,
        "plan": _tree(e["queryPlanner"]["winningPlan"]),
        "examined": e["executionStats"]["totalDocsExamined"],
        "ids": [d["_id"] for d in db.command(find)["cursor"]["firstBatch"]],
    }


@pytest.mark.mongod_live
@pytest.mark.parametrize("coll", ["plain", "fr"])
@pytest.mark.parametrize("sort", [None, {"_id": 1}], ids=["unsorted", "sorted"])
def test_a_collated_find_bounds_and_sorts_as_mongod(
    rust_mongo: Any, mongod: Any, coll: str, sort: dict | None
) -> None:
    ours, theirs = _seed(rust_mongo), _seed(mongod)
    for f in _FILTERS:
        fields = {"filter": f, "collation": _EN, **({"sort": sort} if sort else {})}
        same(_read(ours, coll, fields), _read(theirs, coll, fields))


@pytest.mark.mongod_live
def test_an_array_comparison_bounds_an_uncollated_scan(rust_mongo: Any, mongod: Any) -> None:
    ours, theirs = _seed(rust_mongo), _seed(mongod)
    for op in ("$gt", "$gte", "$lt", "$lte"):
        for v in ([1], ["a"], []):
            fields = {"filter": {"_id": {op: v}}}
            same(_read(ours, "plain", fields), _read(theirs, "plain", fields))


@pytest.mark.mongod_live
def test_collated_commands_answer_as_mongod(rust_mongo: Any, mongod: Any) -> None:
    ours, theirs = _seed(rust_mongo), _seed(mongod)

    def run(db: Any, command: dict) -> dict:
        reply = db.command(command)
        kept = {k: reply.get(k) for k in ("n", "nModified", "values")}
        return {"command": command, "reply": kept, "left": list(db.plain.find())}

    for f in _FILTERS:
        for command in (
            {"count": "plain", "query": f, "collation": _EN},
            {"distinct": "plain", "key": "_id", "query": f, "collation": _EN},
            {
                "update": "plain",
                "updates": [{"q": f, "u": {"$inc": {"n": 1}}, "multi": True, "collation": _EN}],
            },
            {"delete": "plain", "deletes": [{"q": f, "limit": 0, "collation": _EN}]},
        ):
            same(run(ours, command), run(theirs, command))
        for db in (ours, theirs):
            db.plain.delete_many({})
            db.plain.insert_many([{"_id": i} for i in _IDS])
