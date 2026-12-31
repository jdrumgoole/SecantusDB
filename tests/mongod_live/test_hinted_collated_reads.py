"""Hinted reads and writes under a collation, against mongod.

A hint names an index whose keys may follow the operation's collation,
another one, or none. mongod reads that index whichever it is, so the index
decides both the order rows come back in and, when it is sparse or partial,
which rows there are.
"""

from __future__ import annotations

import itertools
from typing import Any

import pytest
from bson import Int64

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same

EN2 = {"locale": "en", "strength": 2}
EN3 = {"locale": "en", "strength": 3}
#: `{"locale": "simple"}` is no collation: a hinted index may be keyed by one
#: all the same.
PLAIN = {"locale": "simple"}

DOCS: list[dict[str, Any]] = [
    {"_id": 1, "a": "b", "n": 3, "t": ["x", "B"]},
    {"_id": 2, "a": "B", "n": 1, "t": ["b"]},
    {"_id": 3, "a": "a", "n": 2, "t": []},
    {"_id": 4, "a": "C", "n": 2, "t": "A"},
    {"_id": 5, "a": "A", "n": 9, "t": ["c", "a"]},
    {"_id": 6, "a": "c", "n": 0},
    {"_id": 7, "n": 5, "t": "z"},
    {"_id": 8, "a": 5, "n": 4, "t": 7},
    {"_id": 9, "a": {"k": "b"}, "n": 6, "t": {"k": "B"}},
    {"_id": 10, "a": {"k": "B"}, "n": 7, "t": {"k": "a"}},
    {"_id": 11, "a": {"k": "a"}, "n": 8, "t": None},
    {"_id": 12, "a": None, "n": 8, "t": ["Z", {"k": "b"}]},
    {"_id": 13, "a": "ab", "n": 8, "t": "ä"},
    {"_id": 14, "a": "ABC", "n": 8, "t": "Ab"},
    {"_id": "k", "a": "abc", "n": 10, "t": "aB"},
    {"_id": "K", "a": "á", "n": 11, "t": "q"},
]

INDEXES: dict[str, tuple[list[tuple[str, Any]], dict[str, Any]]] = {
    "a_en2": ([("a", 1)], {"collation": EN2}),
    "a_desc_en2": ([("a", -1)], {"collation": EN2}),
    "a_en3": ([("a", 1)], {"collation": EN3}),
    "a_plain": ([("a", 1)], {}),
    "a_desc_plain": ([("a", -1)], {}),
    "an_en2": ([("a", 1), ("n", -1)], {"collation": EN2}),
    "an_plain": ([("a", 1), ("n", -1)], {}),
    "a_sparse_en2": ([("a", 1)], {"collation": EN2, "sparse": True}),
    "a_sparse_plain": ([("a", 1)], {"sparse": True}),
    "a_partial_en2": (
        [("a", 1)],
        {"collation": EN2, "partialFilterExpression": {"n": {"$gt": 4}}},
    ),
    "t_en2": ([("t", 1)], {"collation": EN2}),
    "t_desc_en2": ([("t", -1)], {"collation": EN2}),
    "t_plain": ([("t", 1)], {}),
    "t_sparse_en2": ([("t", 1)], {"collation": EN2, "sparse": True}),
    "a_hashed_plain": ([("a", "hashed")], {}),
}

FILTERS: list[dict[str, Any]] = [
    {},
    {"a": "b"},
    {"a": {"$gte": "A", "$lt": "c"}},
    {"a": {"$in": ["ABC", "a", 5]}},
    {"n": {"$gte": 2}},
    {"t": "b"},
    {"$or": [{"a": "b"}, {"n": 8}]},
]

SORTS: list[dict[str, int] | None] = [
    None,
    {"a": 1},
    {"a": -1},
    {"n": 1, "_id": 1},
    {"a": 1, "n": -1},
    {"t": 1},
]


def seed(client: Any, index: str | None) -> Any:
    db = client["hinted_collated"]
    db.drop_collection("c")
    db.c.insert_many(DOCS)
    if index is not None:
        keys, options = INDEXES[index]
        db.c.create_index(keys, name=index, **options)
    return db


def ids(client_db: Any, command: dict[str, Any]) -> Any:
    """The `_id`s a cursor command returned, a command's answer, or its error."""
    answer = mongo_answer(lambda: client_db.command(command))
    if answer[0] == "err":
        return answer
    reply = answer[1]
    if "cursor" in reply:
        return [d.get("_id") for d in reply["cursor"]["firstBatch"]]
    return {k: reply.get(k) for k in ("n", "values", "ok")}


@pytest.mark.parametrize("index", [*INDEXES, "_id_"])
def test_a_hinted_find_returns_what_the_index_holds_in_its_order(
    rust_mongo: Any, mongod: Any, index: str
) -> None:
    made = None if index == "_id_" else index
    ours, theirs = seed(rust_mongo, made), seed(mongod, made)
    differ = []
    for collation, query, sort in itertools.product((EN2, EN3, PLAIN), FILTERS, SORTS):
        command: dict[str, Any] = {
            "find": "c",
            "filter": query,
            "hint": index,
            "collation": collation,
        }
        if sort:
            command["sort"] = sort
        a, b = ids(ours, command), ids(theirs, command)
        if a != b:
            differ.append(f"{collation} {query} {sort}\n    ours   {a}\n    mongod {b}")
    assert not differ, f"{len(differ)} differ\n  " + "\n  ".join(differ[:12])


@pytest.mark.parametrize("index", [*INDEXES, "_id_"])
def test_hinted_counts_distincts_and_pipelines_read_the_same_rows(
    rust_mongo: Any, mongod: Any, index: str
) -> None:
    made = None if index == "_id_" else index
    ours, theirs = seed(rust_mongo, made), seed(mongod, made)
    differ = []
    for collation, query in itertools.product((EN2, EN3, PLAIN), FILTERS):
        shared = {"hint": index, "collation": collation}
        for command in (
            {"count": "c", "query": query, **shared},
            {"distinct": "c", "key": "a", "query": query, **shared},
            {
                "aggregate": "c",
                "pipeline": [{"$match": query}, {"$project": {"n": 1}}],
                "cursor": {},
                **shared,
            },
        ):
            a, b = ids(ours, command), ids(theirs, command)
            if a != b:
                differ.append(f"{command}\n    ours   {a}\n    mongod {b}")
    assert not differ, f"{len(differ)} differ\n  " + "\n  ".join(differ[:12])


@pytest.mark.parametrize("index", [*INDEXES, "_id_"])
def test_hinted_writes_touch_the_same_rows(rust_mongo: Any, mongod: Any, index: str) -> None:
    made = None if index == "_id_" else index
    shared = {"hint": index, "collation": EN2}
    differ = []
    for query in FILTERS:
        writes: list[dict[str, Any]] = [
            {"delete": "c", "deletes": [{"q": query, "limit": 1, **shared}]},
            {"delete": "c", "deletes": [{"q": query, "limit": 0, **shared}]},
            {"update": "c", "updates": [{"q": query, "u": {"$set": {"z": 1}}, **shared}]},
            {
                "update": "c",
                "updates": [{"q": query, "u": {"$set": {"z": 1}}, "multi": True, **shared}],
            },
            {"findAndModify": "c", "query": query, "update": {"$set": {"z": 1}}, **shared},
            {"findAndModify": "c", "query": query, "remove": True, **shared},
            {
                "findAndModify": "c",
                "query": query,
                "sort": {"a": -1},
                "remove": True,
                **shared,
            },
        ]
        for command in writes:
            after = []
            for client in (rust_mongo, mongod):
                db = seed(client, made)
                answer = mongo_answer(lambda db=db, command=command: db.command(command))
                n = answer if answer[0] == "err" else answer[1].get("n")
                after.append([n, list(db.c.find({}, {"z": 1}).sort("n", 1).sort("_id", 1))])
            if after[0] != after[1]:
                differ.append(f"{command}\n    ours   {after[0]}\n    mongod {after[1]}")
    assert not differ, f"{len(differ)} differ\n  " + "\n  ".join(differ[:8])


@pytest.mark.parametrize("ordered_by_index", [False, True])
@pytest.mark.parametrize(
    "change",
    [
        {"update": {"$set": {"z": 1}}},
        {"update": {"$set": {"z": 1}}, "new": True},
        {"update": {"v": 1, "z": 1}},
        {"update": [{"$set": {"z": 1}}], "new": True},
        {"remove": True},
    ],
    ids=["set", "set-new", "replace", "pipeline", "remove"],
)
def test_find_and_modify_changes_the_document_it_returns(
    rust_mongo: Any, mongod: Any, change: dict[str, Any], ordered_by_index: bool
) -> None:
    """`"k"` and `"K"` are two `_id`s, equal under the command's collation:
    the one picked, the one returned and the one written are the same."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client["hinted_collated"]
        db.drop_collection("ids")
        db.ids.insert_many([{"_id": i, "n": n, "v": 1} for n, i in enumerate(["k", "K", "ḱ", "m"])])
        if ordered_by_index:
            db.ids.create_index("n")
        seen = []
        for sort in ({"n": -1}, {"n": 1}, {"_id": -1}):
            for query in ({"v": 1, "n": {"$lt": 3}}, {"_id": "k"}):
                command = {"findAndModify": "ids", "query": query, "sort": sort, **change}
                value = db.command({**command, "collation": {"locale": "en", "strength": 1}})[
                    "value"
                ]
                seen.append([value, sorted(db.ids.find(), key=str)])
        answers.append(seen)
    same(answers[0], answers[1])


PARTIAL = {"$and": [{"n": {"$gt": 1}}, {"n": {"$exists": True}}], "a": {"$type": "string"}}
TWINS: dict[str, list[tuple[list[tuple[str, Any]], dict[str, Any]]]] = {
    "collation": [([("a", 1)], {}), ([("a", 1)], {"collation": EN2})],
    "three": [
        ([("a", 1)], {"collation": EN2, "expireAfterSeconds": 5}),
        ([("a", 1)], {"sparse": True}),
        ([("a", 1)], {}),
    ],
    "unique": [
        ([("a", 1)], {"unique": True, "partialFilterExpression": PARTIAL}),
        ([("a", 1)], {"unique": True, "sparse": True, "collation": {"locale": "fr"}}),
    ],
    "multikey": [([("t", 1)], {}), ([("t", 1)], {"sparse": True})],
    "wildcard": [([("$**", 1)], {}), ([("$**", 1)], {"collation": EN2})],
    "hashed": [([("a", "hashed")], {}), ([("a", "hashed")], {"sparse": True})],
    "geo": [([("g", "2dsphere")], {}), ([("g", "2dsphere")], {"collation": EN2})],
    "options": [
        (
            [("a", 1)],
            {
                "storageEngine": {"wiredTiger": {"configString": ""}},
                "expireAfterSeconds": 9,
                "partialFilterExpression": {"n": 1},
                "background": True,
            },
        ),
        ([("a", 1)], {"collation": EN2, "expireAfterSeconds": 4, "sparse": True}),
    ],
    "compound": [
        ([("a", 1), ("t", -1)], {}),
        ([("a", 1), ("t", -1)], {"partialFilterExpression": {"n": {"$gt": 1}}}),
    ],
}


def twins(client: Any, made: str, hidden: bool = False) -> tuple[Any, dict[str, Any]]:
    db = seed(client, None)
    db.c.update_one({"_id": 1}, {"$set": {"g": {"type": "Point", "coordinates": [1, 1]}}})
    db.drop_collection("v")
    db.command({"create": "v", "viewOn": "c", "pipeline": []})
    for n, (keys, options) in enumerate(TWINS[made]):
        more = {"hidden": True} if hidden and n else {}
        db.c.create_index(keys, name=f"i{9 - n}", **options, **more)
    return db, dict(TWINS[made][0][0])


@pytest.mark.parametrize("made", TWINS)
def test_a_key_pattern_that_names_two_indexes_is_refused(
    rust_mongo: Any, mongod: Any, made: str
) -> None:
    (ours, hint), (theirs, _) = twins(rust_mongo, made), twins(mongod, made)
    q = {"$or": [{"a": "b"}, {"n": 2}]}
    paged = {"sort": {"n": 1}, "projection": {"a": 1}, "skip": 1, "limit": 3}
    match = [{"$match": q}]
    change = {"$set": {"z": 1}}
    near = {"near": {"type": "Point", "coordinates": [1, 1]}, "distanceField": "d", "key": "g"}
    commands: list[dict[str, Any]] = [
        {"find": "c", "filter": q},
        {"find": "c", "filter": {}, **paged},
        {"find": "c", "filter": {"_id": 3}},
        {"find": "c", "filter": q, "collation": EN2},
        {"find": "v", "filter": q},
        {"count": "c", "query": q},
        {"distinct": "c", "key": "a", "query": q},
        {"aggregate": "c", "pipeline": match, "cursor": {}},
        {"aggregate": "v", "pipeline": match, "cursor": {}},
        {"aggregate": "c", "pipeline": match, "cursor": {}, "collation": EN2},
        {"aggregate": "c", "pipeline": [{"$geoNear": near}], "cursor": {}},
        {"aggregate": "c", "pipeline": [{"$geoNear": near}], "cursor": {}, "collation": EN2},
        {"aggregate": "c", "pipeline": [{"$geoNear": near}], "cursor": {}, "hint": "nope"},
        {"aggregate": "c", "pipeline": [{"$geoNear": near}], "cursor": {}, "hint": {"zz": 1}},
        {"findAndModify": "c", "query": q, "update": change},
        {"findAndModify": "c", "query": {"_id": 3}, "remove": True},
    ]
    commands = [{**c, "hint": c.get("hint", hint)} for c in commands]
    commands += [{"explain": c} for c in commands]
    for spelled in ({k: float(v) for k, v in hint.items() if v in (1, -1)},):
        if spelled:
            commands.append({"find": "c", "filter": q, "hint": spelled})
    commands += [
        {"delete": "c", "deletes": [{"q": q, "limit": 0, "hint": hint}]},
        {"update": "c", "updates": [{"q": q, "u": change, "multi": True, "hint": hint}]},
        {"update": "c", "updates": [{"q": {"_id": 3}, "u": change, "hint": hint}]},
    ]

    def answer(db: Any, command: dict[str, Any]) -> Any:
        got = mongo_answer(lambda: db.command(command))
        return got if got[0] == "err" else ("ok", got[1].get("n"), got[1].get("writeErrors"))

    differ = []
    for command in commands:
        a, b = answer(ours, command), answer(theirs, command)
        if a != b:
            differ.append(f"{command}\n  ours   {a}\n  mongod {b}")
    assert not differ, f"{len(differ)} of {len(commands)}:\n" + "\n".join(differ)


def test_a_hidden_twin_leaves_the_key_pattern_naming_one(rust_mongo: Any, mongod: Any) -> None:
    (ours, _), (theirs, _) = (twins(c, "collation", hidden=True) for c in (rust_mongo, mongod))
    for hint in ({"a": 1}, {"a": 1.0}, {"a": Int64(1)}, {"a": 1.5}, {"a": True}, {"a": -1}):
        for command in (
            {"find": "c", "filter": {}, "hint": hint},
            {"count": "c", "query": {}, "hint": hint},
        ):
            a, b = ids(ours, command), ids(theirs, command)
            assert a == b, f"{command}\n  {a}\n  {b}"


def test_the_matrix_reads_every_index_it_hints(mongod: Any) -> None:
    """The comparisons above would be empty if a hint were ignored."""
    for index in INDEXES:
        db = seed(mongod, index)
        plan = db.command(
            {
                "explain": {"find": "c", "filter": {}, "hint": index, "collation": EN2},
                "verbosity": "queryPlanner",
            }
        )
        assert index in str(plan["queryPlanner"]["winningPlan"]), index


@pytest.mark.parametrize("kind", ["2d", "2dsphere", "hashed", 1])
def test_which_kinds_of_index_take_a_collation(rust_mongo: Any, mongod: Any, kind: Any) -> None:
    ours, theirs = rust_mongo["hinted_collated"], mongod["hinted_collated"]
    for own, default, more in itertools.product(
        (EN2, PLAIN, None), (None, EN2), ({}, {"v": 2}, {"background": True})
    ):
        answers = []
        for db in (ours, theirs):
            db.drop_collection("k")
            db.create_collection("k", **({"collation": default} if default else {}))
            spec: dict[str, Any] = {"key": {"g": kind}, "name": "i"}
            if own:
                spec["collation"] = own
            spec |= more
            command = {"createIndexes": "k", "indexes": [spec]}
            answer = mongo_answer(lambda db=db, command=command: db.command(command))
            answers.append(answer if answer[0] == "err" else [dict(i) for i in db.k.list_indexes()])
        assert answers[0] == answers[1], f"{own} {default} {more}"
