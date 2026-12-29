"""An upsert mongod refuses: in what order it looks, and what it leaves.

Measured on mongod 8.2.11 (2026-12-29, found with RM-843): an upsert's
collection is made before its statement is read, so a refused one leaves an
empty collection, and a hint is judged against that collection. `$expr` in
an upsert's query is 224 whether or not a document matches: after the update,
collation and array filters are read, before the query, sort, projection and
hint are. An `update` or `findAndModify` sort is checked as a `find`'s is.
"""

from __future__ import annotations

from typing import Any

import pytest
from pymongo.errors import OperationFailure

pytestmark = pytest.mark.mongod_live

DB = "upsert_refusals"
EXPR = {"$expr": {"$eq": ["$n", 5]}}
SET = {"$set": {"z": 1}}
UNKNOWN = {"$foo": {"z": 1}}
UNUSED = [{"x": 1}]
NO_LOCALE = {"locale": "zz"}

# Options over `{q: EXPR, u: SET, upsert: true}`, for both commands.
STATEMENTS: dict[str, dict] = {
    "expr": {},
    "expr-nested": {"q": {"$or": [{"$and": [EXPR]}, {"n": 5}]}},
    "expr-and-unknown-modifier": {"u": UNKNOWN},
    "expr-and-conflict": {"u": {"$set": {"z": 1}, "$inc": {"z": 1}}},
    "expr-and-bad-stage": {"u": [{"$foo": 1}]},
    "expr-and-bad-query": {"q": {**EXPR, "n": {"$foo": 1}}},
    "expr-and-bad-expression": {"q": {"$expr": {"$foo": 1}}},
    "expr-and-undefined-variable": {"q": {"$expr": {"$eq": ["$$q", 1]}}},
    "expr-and-bad-sort": {"sort": {"n": 7}},
    "expr-and-bad-hint": {"hint": "nope"},
    "expr-and-bad-collation": {"collation": NO_LOCALE},
    "expr-and-unused-filter": {"arrayFilters": UNUSED},
    "bad-query": {"q": {"n": {"$foo": 1}}},
    "bad-hint": {"q": {"n": 1}, "hint": "nope"},
    "bad-sort": {"q": {"n": 1}, "sort": {"n": 7}},
    "sort-by-string": {"q": {"n": 1}, "sort": {"n": "x"}},
    "bad-collation": {"q": {"n": 1}, "collation": NO_LOCALE},
    "unused-filter": {"q": {"n": 1}, "arrayFilters": UNUSED},
    "immutable-id": {"q": {"_id": 1}, "u": {"$set": {"_id": 2}}},
    "text": {"q": {"$text": {"$search": "x"}}},
    "no-upsert-bad-sort": {"q": {"n": 5}, "sort": {"n": 7}, "upsert": False},
    "no-upsert-bad-query": {"q": {"n": {"$foo": 1}}, "upsert": False},
    "no-upsert-unknown-modifier": {"q": {"n": 50}, "u": UNKNOWN, "upsert": False},
    "accepted": {"q": {"n": 1}},
}


def _command(name: str, options: dict) -> dict:
    spec = {"q": EXPR, "u": SET, "upsert": True, **options}
    if name == "update":
        return {"update": "c", "updates": [spec]}
    return {"findAndModify": "c", "query": spec.pop("q"), "update": spec.pop("u"), **spec}


def _refusal(client: Any, command: dict, seeded: bool) -> tuple:
    db = client[DB]
    db.drop_collection("c")
    if seeded:
        db.c.insert_one({"_id": 1, "n": 5})
    try:
        reply = db.command(command)
    except OperationFailure as e:
        reply = e.details
    errors = [(e["code"], e["errmsg"]) for e in reply.get("writeErrors", [])]
    names = db.list_collection_names(filter={"name": "c"})
    return reply["ok"], reply.get("code"), reply.get("errmsg"), errors, names


@pytest.mark.parametrize("seeded", [False, True], ids=["missing", "seeded"])
@pytest.mark.parametrize("command", ["update", "findAndModify"])
def test_a_refused_upsert(rust_mongo: Any, mongod: Any, command: str, seeded: bool) -> None:
    differ = {}
    for name, options in STATEMENTS.items():
        theirs = _refusal(mongod, _command(command, options), seeded)
        ours = _refusal(rust_mongo, _command(command, options), seeded)
        if ours != theirs:
            differ[name] = {"ours": ours, "mongod": theirs}
    assert not differ, differ


@pytest.mark.parametrize(
    "sort", [{"n": 0}, {"n": "x"}, {"n": {"$meta": "zz"}}, {"": 1}, {"n": 1.5}]
)
def test_find_and_modify_checks_its_sort(rust_mongo: Any, mongod: Any, sort: dict) -> None:
    for action in ({"update": SET}, {"remove": True}):
        command = {"findAndModify": "c", "query": {"n": 5}, "sort": sort, **action}
        assert _refusal(rust_mongo, command, True) == _refusal(mongod, command, True)


def test_a_refused_upsert_logs_its_create(rust_mongo: Any, mongod_rs: Any) -> None:
    def events(client: Any) -> list:
        db = client[DB]
        db.drop_collection("c")
        seen = []
        with db.watch(show_expanded_events=True, max_await_time_ms=500) as stream:
            for q in ({"n": 1}, EXPR):
                db.drop_collection("c")
                try:
                    db.command({"findAndModify": "c", "query": q, "update": SET, "upsert": True})
                except OperationFailure as e:
                    assert e.code == 224
            while (event := stream.try_next()) is not None:
                seen.append(event["operationType"])
        return seen

    theirs = events(mongod_rs)
    assert theirs == ["create", "insert", "drop", "create"], theirs
    assert events(rust_mongo) == theirs
