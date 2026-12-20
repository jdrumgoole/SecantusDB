"""A command that would write the live oplog, drop it, or drop the database
that holds it is refused as mongod refuses it: 73 `cannot write to
local.oplog.rs` for a write or an index build, 5255000 for `drop`, and 20 for
a rename onto it and for `dropDatabase` on `local`. Before 2026-12-20 this
server answered `insert` / `update` / `delete` with 13, never returned from a
`findAndModify`, inserted through `bulkWrite`, and acknowledged
`createIndexes`, `drop`, a rename onto it and `dropDatabase` (measured
8.2.11 as a replica set, 2026-12-20)."""

from __future__ import annotations

from typing import Any

import pymongo.errors
import pytest

from tests.mongod_live.conftest import same

REFUSED: list[tuple[str, str, dict[str, Any]]] = [
    ("insert", "local", {"insert": "oplog.rs", "documents": [{"x": 1}]}),
    ("update", "local", {"update": "oplog.rs", "updates": [{"q": {}, "u": {"$set": {"z": 1}}}]}),
    ("delete", "local", {"delete": "oplog.rs", "deletes": [{"q": {}, "limit": 1}]}),
    (
        "findAndModify update",
        "local",
        {"findAndModify": "oplog.rs", "query": {}, "update": {"$set": {"z": 1}}},
    ),
    ("findAndModify remove", "local", {"findAndModify": "oplog.rs", "query": {}, "remove": True}),
    (
        "bulkWrite",
        "admin",
        {
            "bulkWrite": 1,
            "ops": [{"insert": 0, "document": {"x": 1}}],
            "nsInfo": [{"ns": "local.oplog.rs"}],
        },
    ),
    (
        "createIndexes",
        "local",
        {"createIndexes": "oplog.rs", "indexes": [{"key": {"x": 1}, "name": "x_1"}]},
    ),
    ("drop", "local", {"drop": "oplog.rs"}),
    ("rename from", "admin", {"renameCollection": "local.oplog.rs", "to": "local.x"}),
    (
        "rename onto",
        "admin",
        {"renameCollection": "oplogw.src", "to": "local.oplog.rs", "dropTarget": True},
    ),
    ("dropDatabase", "local", {"dropDatabase": 1}),
]


def _refusal(client: Any, db: str, command: dict[str, Any]) -> tuple:
    try:
        client[db].command(command)
    except pymongo.errors.OperationFailure as e:
        details = e.details or {}
        return ("err", details.get("code"), details.get("codeName"), details.get("errmsg"))
    return ("ok",)


@pytest.mark.parametrize("case", REFUSED, ids=[c[0] for c in REFUSED])
def test_a_write_to_the_live_oplog_is_refused_as_mongod_refuses_it(
    rust_mongo: Any, mongod_rs: Any, case: tuple[str, str, dict[str, Any]]
) -> None:
    _, db, command = case
    for client in (rust_mongo, mongod_rs):
        client["oplogw"]["src"].insert_one({})
    theirs = _refusal(mongod_rs, db, command)
    assert theirs[0] == "err", f"mongod accepted {command}"
    same(_refusal(rust_mongo, db, command), theirs)


def test_the_oplog_is_as_long_after_the_refusals(rust_mongo: Any) -> None:
    """None of the refused commands wrote or removed an entry."""
    oplog = rust_mongo["local"]["oplog.rs"]
    before = oplog.count_documents({})
    for _, db, command in REFUSED:
        assert _refusal(rust_mongo, db, command)[0] == "err"
    assert oplog.count_documents({}) == before
    assert oplog.count_documents({"x": 1}) == 0


def test_another_collection_of_local_takes_writes(rust_mongo: Any, mongod_rs: Any) -> None:
    command = {"insert": "oplogw_other", "documents": [{"x": 1}]}
    theirs = mongod_rs["local"].command(command)
    assert theirs["n"] == 1
    assert rust_mongo["local"].command(command)["n"] == 1
