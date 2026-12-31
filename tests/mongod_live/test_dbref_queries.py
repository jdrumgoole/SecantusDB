"""Queries that name the fields of a DBRef, and `$pull`'s condition, against
mongod 8.2.11.

`$ref`, `$id` and `$db` are field names wherever a query may name a field: at
the top level, in an `$elemMatch`, and in the condition `$pull` tests elements
with, so `{$pull: {refs: DBRef("c", 1)}}` removes a reference. What they are
given is a value, whatever it looks like. A field's own condition is a DBRef,
and so a value, when it holds `$ref` and `$id`; with one of them it is refused.
"""

from __future__ import annotations

from typing import Any

import pytest
from bson import SON, DBRef, Regex

from tests.mongod_live.conftest import mongo_answer, same

REF = SON([("$ref", "x"), ("$id", 1)])
REF_IN_DB = SON([("$ref", "x"), ("$id", 1), ("$db", "z")])
ELEMENTS: list[Any] = [
    1,
    2,
    "a",
    None,
    {"b": 2},
    REF,
    REF_IN_DB,
    SON([("$id", 1), ("$ref", "x")]),
    {"$id": 1},
    {"$ref": "x"},
    {"$ref": ["x"]},
    {"$ref": Regex("x")},
    {"$ref": {"$in": ["x"]}},
    {"$ref": None},
    {"b": REF},
]
DOCS: list[dict] = [
    {"_id": 1, "a": ELEMENTS, "b": REF},
    {"_id": 2, "a": [DBRef("x", 2)], "b": {"$id": 1}},
    {"_id": 3, "a": [1, 5], "b": SON([("$db", "z"), ("$ref", "x"), ("$id", 1)])},
    {"_id": 4, "b": {"$db": "z"}},
]


def _with(*pairs: tuple[str, Any]) -> dict:
    return SON(pairs)


# Conditions that stand where a document's fields are named.
OBJECTS: list[dict] = [
    REF,
    REF_IN_DB,
    _with(("$ref", "x"), ("$id", 2)),
    _with(("$id", 1), ("$ref", "x")),
    _with(("$ref", "x"), ("$db", "z")),
    _with(("$ref", 3), ("$id", 1)),
    _with(("$ref", "x"), ("q", 1)),
    _with(("b", 1), ("$ref", "x")),
    {"$ref": "x"},
    {"$id": 1},
    {"$db": "z"},
    {"$ref": None},
    {"$ref": ["x"]},
    {"$ref": Regex("x")},
    {"$ref": {"$in": ["x"]}},
    {"$id": {"$gte": 1}},
    {"$ref": {"$foo": 1}},
    {"$ref": {"$exists": True}},
    {"$ref": REF},
    {"$and": [{"$ref": "x"}]},
    {"$or": [{"$id": 1}, {"b": 2}]},
    {"$or": [{"$ref": "x"}, {"$ref": "y"}]},
    {"$or": [{"$ref": "x"}, {"$ref": "x"}]},
    {"$or": [{"$ref": Regex("x")}, {"$ref": Regex("x")}]},
    {"$nor": [{"$ref": "x"}]},
    {"$nor": [{"$ref": "x"}, {"$id": 1}]},
    _with(("$ref", "x"), ("$gt", 1)),
    _with(("$ref", "x"), ("$foo", 1)),
    _with(("$gt", 1), ("$ref", "x")),
    _with(("$gt", 1), ("$id", "x")),
    _with(("$exists", True), ("$ref", "x")),
    {"$ref.x": 1},
    {"$refx": 1},
    {"$not": {"$gt": 1}},
    {"$not": Regex("a")},
    {"$not": 3},
    _with(("$gt", 0), ("$not", {"$gt": 1})),
    {"b": {"$not": {"$gt": 1}}},
    {"b": {"$id": 1}},
    {"b": REF},
]
# Conditions on the field `b`.
VALUES: list[Any] = [
    REF,
    _with(("$id", 1), ("$ref", "x")),
    _with(("$db", "z"), ("$ref", "x"), ("$id", 1)),
    _with(("$gt", 1), ("$ref", "x"), ("$id", 1)),
    _with(("$ref", "x"), ("$id", 1), ("$gt", 3)),
    _with(("q", 1), ("$ref", "x"), ("$id", 1)),
    {"$id": 1},
    {"$db": "z"},
    {"$ref": "x"},
    _with(("$ref", "x"), ("$db", "z")),
    _with(("$ref", "x"), ("q", 1)),
    _with(("$gt", 1), ("$id", 1)),
    {"$eq": {"$id": 1}},
    {"$ne": {"$id": 1}},
    {"$gte": {"$id": 1}},
    {"$in": [REF]},
    {"$in": [{"$id": 1}]},
    {"$nin": [{"$id": 1}]},
    {"$in": [_with(("$ref", "x"), ("q", 1))]},
    {"$all": [REF]},
    {"$all": [{"$id": 1}]},
    {"$not": {"$id": 1}},
    {"$not": REF},
]
FILTERS: list[dict] = [
    *OBJECTS,
    *({"a": {"$elemMatch": q}} for q in OBJECTS),
    *({"b": v} for v in VALUES),
    {"a": {"$not": {"$elemMatch": {"$ref": "x"}}}},
    {"a": {"$all": [{"$elemMatch": {"$ref": "x"}}]}},
    _with(("$ref", None), ("_id", 3)),
    _with(("$ref", "x"), ("a", 3), ("$or", [{"$id": 1}, {"b": 2}]), ("z", {"$gt": 3})),
]
SCHEMAS: list[dict] = [
    {"$jsonSchema": 3},
    {"$jsonSchema": {}},
    {"$jsonSchema": {"foo": 1}},
    {"$and": [{"$jsonSchema": 3}]},
    {"$nor": [{"$jsonSchema": {}}]},
    {"a": {"$elemMatch": {"$jsonSchema": 3}}},
    {"a": {"$not": {"$elemMatch": {"$jsonSchema": {}}}}},
    {"$elemMatch": {"$jsonSchema": {}}},
    _with(("$gt", 1), ("$jsonSchema", {})),
    _with(("$jsonSchema", 3), ("$in", 1)),
    _with(("b", {"$in": 1}), ("$jsonSchema", 3)),
]


def _stored(client: Any, docs: list[dict] = DOCS) -> Any:
    coll = client["mongod_live_dbref"]["c"]
    coll.drop()
    coll.insert_many(docs)
    return coll


def _ids(coll: Any, **kwargs: Any) -> list:
    return sorted(d["_id"] for d in coll.find(**kwargs))


@pytest.mark.parametrize("indexed", [False, True], ids=["", "indexed"])
def test_a_query_names_the_fields_of_a_reference(
    rust_mongo: Any, mongod: Any, indexed: bool
) -> None:
    def answers(client: Any) -> list:
        coll = _stored(client)
        if indexed:
            coll.create_index("a")
            coll.create_index("b")
        out = []
        for q in FILTERS:
            blocked = [{"$sort": {"_id": 1}}, {"$limit": 9}, {"$match": q}]
            out.append(
                (
                    q,
                    mongo_answer(lambda q=q: _ids(coll, filter=q)),
                    mongo_answer(lambda p=blocked: [d["_id"] for d in coll.aggregate(p)]),
                )
            )
        return out

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)


def test_an_explain_shows_the_path(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list:
        coll = _stored(client)

        def parsed(q: dict) -> Any:
            plan = coll.database.command("explain", {"find": "c", "filter": q})["queryPlanner"]
            return plan["parsedQuery"], plan["winningPlan"].get("filter")

        return [(q, mongo_answer(lambda q=q: parsed(q))) for q in FILTERS]

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)


def test_pull_reads_its_condition(rust_mongo: Any, mongod: Any) -> None:
    updates: list[dict] = [
        *({"$pull": {"a": q}} for q in [*OBJECTS, *SCHEMAS]),
        *(
            {"$pull": {path: {"$in": 1}}}
            for path in ("", "a.", "a..b", "$.a", "a.$.b.$", "$[x].a", "a.$[x]", "$a")
        ),
        {"$pull": _with(("a", {"$in": 1}), ("", 1))},
        {"$pull": _with(("", 1), ("a", {"$in": 1}))},
        _with(("$pull", {"a": {"$in": 1}}), ("$set", {"": 1})),
        _with(("$set", {"": 1}), ("$pull", {"a": {"$in": 1}})),
    ]

    def answers(client: Any) -> list:
        out = []
        for u in updates:
            coll = _stored(client)

            def run(u: dict = u, coll: Any = coll) -> Any:
                return coll.update_many({}, u).modified_count

            out.append((u, mongo_answer(run), list(coll.find().sort("_id", 1))))
        return out

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)


def test_where_else_a_reference_is_named(rust_mongo: Any, mongod: Any) -> None:
    """Projections, array filters, a delete, a `$graphLookup`'s restriction, and
    what an upsert takes from its query."""

    def answers(client: Any) -> list:
        out = []

        def ask(name: Any, act: Any) -> None:
            coll = _stored(client)
            answer = mongo_answer(lambda: act(coll))
            out.append((name, answer, list(coll.find().sort("_id", 1))))

        for inner in [*OBJECTS, *SCHEMAS]:
            projection = {"a": {"$elemMatch": inner}}
            ask(projection, lambda c, p=projection: list(c.find({}, p).sort("_id", 1)))
        for f in [{"e": {"$ref": "x"}}, {"e": REF}, {"e.$ref": "x"}, {"$jsonSchema": {}}] + [
            {"e": {"$elemMatch": s}} for s in SCHEMAS
        ]:
            ask(
                f,
                lambda c, f=f: (
                    c.update_one(
                        {"_id": 1}, {"$set": {"a.$[e]": 0}}, array_filters=[f]
                    ).modified_count
                ),
            )
        for q in OBJECTS:
            ask(q, lambda c, q=q: c.delete_many(q).deleted_count)
            restricted = {
                "$graphLookup": {
                    "from": "c",
                    "startWith": "$_id",
                    "connectFromField": "none",
                    "connectToField": "_id",
                    "as": "r",
                    "restrictSearchWithMatch": q,
                }
            }
            stages = [restricted, {"$sort": {"_id": 1}}, {"$project": {"n": {"$size": "$r"}}}]
            ask(q, lambda c, s=stages: list(c.aggregate(s)))
        for q in [
            {"$ref": "y", "_id": 9},
            {"$id": {"$gt": 4}, "_id": 9},
            {"$and": [{"$ref": "y"}, {"$ref": "y"}], "_id": 9},
            {"_id": 9, "b": DBRef("y", 1)},
            {"_id": 9, "b": {"$in": [DBRef("y", 1)]}},
            {"_id": 9, "b": {"$eq": DBRef("y", 1)}},
        ]:
            ask(
                q,
                lambda c, q=q: c.update_one(q, {"$set": {"z": 1}}, upsert=True).upserted_id,
            )
        return out

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)


# Conditions an array filter gives the element it names, or gives in place of it.
ARRAY_FILTERS: list[dict] = [
    *({"e": v} for v in VALUES),
    *(
        {"e": {op: arg}}
        for op, arg in [
            ("$in", 1),
            ("$all", 1),
            ("$mod", [0, 1]),
            ("$size", -1),
            ("$type", "foo"),
            ("$regex", "("),
            ("$options", "i"),
            ("$not", 3),
            ("$geoWithin", 1),
            ("$near", [1, 1]),
            ("$nearSphere", [1, 1]),
            ("$exists", "x"),
            ("$expr", 1),
            ("$foo", 1),
            ("$elemMatch", {"$foo": 1}),
            ("$elemMatch", {"$expr": True}),
            ("$elemMatch", {"$text": 1}),
            ("$elemMatch", {"$where": "1"}),
        ]
    ),
    {"$where": "1"},
    {"$expr": True},
    {"$text": 3},
    {"$text": {"$search": "x"}},
    {"$comment": "x"},
    {"$foo": 1},
    {"$not": {"e": 1}},
    {"$and": []},
    {"$and": 3},
    {"$alwaysTrue": 1},
    {"$sampleRate": 0.5},
    {"$or": [{"e": 1}, {"e": {"$foo": 1}}]},
    {"$or": [{"e": 1}, {"e.b": 2}]},
    {"$or": [{"e": {"$near": [1, 1]}}]},
    {"$nor": [{"e": {"$in": 1}}]},
    _with(("e", 1), ("$expr", True)),
    _with(("e", 1), ("$comment", "x")),
    _with(("e", 1), ("$foo", 3)),
    _with(("e", 1), ("$text", 3)),
    _with(("e", 1), ("$alwaysTrue", 1)),
    _with(("e", 1), ("$jsonSchema", {})),
    _with(("e", 1), ("f", {"$foo": 1})),
    _with(("1", 1), ("e", {"$in": 1})),
    {"E": {"$in": 1}},
    {"": 1},
]


def test_an_array_filter_is_parsed_as_a_query(rust_mongo: Any, mongod: Any) -> None:
    """An operator mongod does not know was ignored, and the update ran."""

    def answers(client: Any) -> list:
        out = []
        for f in ARRAY_FILTERS:
            coll = _stored(client)

            def run(f: dict = f, coll: Any = coll) -> Any:
                change = {"$set": {"a.$[e]": 0}}
                return coll.update_one({"_id": 1}, change, array_filters=[f]).modified_count

            out.append((f, mongo_answer(run), coll.find_one({"_id": 1})))
        return out

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)


@pytest.mark.parametrize("collation", [None, {"locale": "en", "strength": 2}], ids=["", "folded"])
def test_an_elem_match_projection_tests_as_the_filter_does(
    rust_mongo: Any, mongod: Any, collation: dict | None
) -> None:
    """The object form refused the logical operators, and tried its fields on
    elements that are not documents."""
    elements = [[1, 2], {"b": "x"}, "x", [[5]], {"b": [1, 7]}, {"c": None}, [{"b": "x"}]]
    conditions: list[dict] = [
        {"0": 1},
        {"0": [5]},
        {"0.b": "x"},
        {"b": "X"},
        {"b": {"$gt": 3}},
        {"b": {"$elemMatch": {"$gt": 3}}},
        {"b": {"$elemMatch": {"$where": "1"}}},
        {"x": None},
        {"$eq": "X"},
        {"$in": ["X"]},
        {"$ne": [1, 2]},
        {"$gt": 4},
        {"$size": 2},
        {"$type": "array"},
        {"$not": {"$size": 2}},
        {"$not": {"$elemMatch": {"$gt": 1}}},
        {"$or": [{"b": 7}]},
        {"$and": [{"b": 1}, {"b": 7}]},
        {"$and": [{"$where": "1"}]},
        {"$nor": [{"b": 1}]},
        {"$nor": [{"b": "X"}]},
        {"$comment": "x"},
        _with(("$comment", "x"), ("b", 7)),
        {"$alwaysTrue": 1},
        {"$alwaysFalse": 1},
        {"$sampleRate": 1.0},
        {"$expr": True},
        {"$where": "1"},
        {},
    ]

    def answers(client: Any) -> list:
        coll = _stored(client, [{"_id": 1, "a": elements}])
        folded = {"collation": collation} if collation else {}
        return [
            (
                cond,
                mongo_answer(lambda q=q: list(coll.find(q, **folded))),
                mongo_answer(lambda q=q: list(coll.find({}, q, **folded))),
            )
            for cond in conditions
            for q in [{"a": {"$elemMatch": cond}}]
        ]

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)


def test_an_explain_reads_an_elem_match_as_a_query(rust_mongo: Any, mongod: Any) -> None:
    either = {"$or": [{"b": 1}, {"b": 2}]}
    inner: list[dict] = [
        {"b": 1},
        _with(("b", 1), ("c", 2)),
        _with(("c", 1), ("b", _with(("$gt", 1), ("$lt", 0)))),
        either,
        {"$or": [{"b": 1}, {"b": 1}]},
        {"$or": [{"b": {"$gt": 1}}, {"b": {"$gt": 1}}]},
        {"$or": [{"b": 1}, {"b": 2}, {"c": {"$gt": 3}}]},
        _with(("d", 1), ("$or", either["$or"])),
        {"$and": [{"b": 1}]},
        {"$nor": [{"b": 1}, {"c": 1}]},
        {"b": {"$ne": 1}},
        {"b": {"$exists": 0}},
        {"b": {"$not": {"$elemMatch": either}}},
        {},
    ]
    filters = [
        q
        for i in inner
        for m in [{"$elemMatch": i}]
        for q in [{"a": m}, {"a": {"$not": m}}, {"a": {"$all": [m]}}, {"a": m, "z": 1}]
    ]

    def answers(client: Any) -> list:
        coll = _stored(client)

        def explain(command: dict) -> Any:
            return coll.database.command("explain", command)

        def matched(q: dict) -> Any:
            stages = [{"$sort": {"_id": 1}}, {"$limit": 3}, {"$match": q}]
            plan = explain({"aggregate": "c", "pipeline": stages, "cursor": {}})
            return [s["$match"] for s in plan["stages"] if "$match" in s]

        def parsed(q: dict) -> Any:
            return explain({"find": "c", "filter": q})["queryPlanner"]["parsedQuery"]

        return [
            (q, mongo_answer(lambda q=q: parsed(q)), mongo_answer(lambda q=q: matched(q)))
            for q in filters
        ]

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)
