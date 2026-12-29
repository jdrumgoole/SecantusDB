"""What a failed statement ends, against mongod 8.2.

A failed operation inside a `bulkWrite` in a transaction aborts the
transaction on mongod; here the operations before it were committed. An
`applyOps` update that fails the collection's validator ends the command with
121, where a failed insert is only left unapplied; here the entries after it
ran (measured 8.2.12, 2026-12-29).
"""

from __future__ import annotations

from typing import Any

import pytest
from pymongo.errors import OperationFailure

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same

BULKS: dict[str, tuple[list[dict], bool]] = {
    "a duplicate": ([{"insert": 0, "document": {"_id": 1}}], True),
    "after a good insert": (
        [{"insert": 0, "document": {"_id": 6}}, {"insert": 0, "document": {"_id": 1}}],
        True,
    ),
    "before a good insert, unordered": (
        [{"insert": 0, "document": {"_id": 1}}, {"insert": 0, "document": {"_id": 5}}],
        False,
    ),
    "a bad update": ([{"update": 0, "filter": {}, "updateMods": {"$set": {"_id": 9}}}], True),
    "nothing wrong": ([{"insert": 0, "document": {"_id": 7}}], True),
}


@pytest.mark.parametrize("name", BULKS)
def test_a_failed_bulk_operation_aborts_its_transaction(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    ops, ordered = BULKS[name]

    def run(client: Any) -> Any:
        client.drop_database("ended_bulk")
        db = client.ended_bulk
        db.c.insert_one({"_id": 1})
        with client.start_session() as session:
            session.start_transaction()
            reply = client.admin.command(
                "bulkWrite",
                1,
                ops=ops,
                nsInfo=[{"ns": "ended_bulk.c"}],
                ordered=ordered,
                session=session,
            )
            results = [(r["ok"], r.get("code")) for r in reply["cursor"]["firstBatch"]]
            code = None
            try:
                session.commit_transaction()
            except OperationFailure as e:
                code = e.code
        return results, code, sorted(d["_id"] for d in db.c.find())

    same(run(rust_mongo), run(mongod_rs))


def test_an_invalid_update_ends_apply_ops(rust_mongo: Any, mongod: Any) -> None:
    ns = {"ns": "ended_apply.c"}
    good = [{"op": "i", **ns, "o": {"_id": i, "x": 1}} for i in (10, 11)]
    bad = {
        "a diff": {"op": "u", "o2": {"_id": 1}, "o": {"$v": 2, "diff": {"u": {"x": 9}}}},
        "a replacement": {"op": "u", "o2": {"_id": 1}, "o": {"_id": 1, "x": 9}},
        "an upsert": {"op": "u", "b": True, "o2": {"_id": 2}, "o": {"_id": 2, "x": 9}},
        "an insert": {"op": "i", "o": {"_id": 3, "x": 9}},
    }

    def run(client: Any) -> dict:
        out = {}
        for name, entry in bad.items():
            client.drop_database("ended_apply")
            db = client.ended_apply
            db.create_collection("c", validator={"x": {"$lt": 5}})
            db.c.insert_one({"_id": 1, "x": 1})
            try:
                reply = client.admin.command("applyOps", [good[0], {**ns, **entry}, good[1]])
            except OperationFailure as e:
                reply = e.details
            keys = ("ok", "applied", "results", "code", "codeName", "errmsg", "errInfo")
            out[name] = (
                {k: reply[k] for k in keys if k in reply},
                mongo_answer(lambda db=db: sorted(d["_id"] for d in db.c.find())),
            )
        return out

    same(run(rust_mongo), run(mongod))
