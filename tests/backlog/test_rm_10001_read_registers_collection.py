"""RM-10001: a read of a collection that does not exist must not register it.

Once any `collMod` had moved an index (`index_order` holds an entry), the
planner's read of a collection's index order minted a UUID for the collection
it was asked about, and minting writes the registry row. For a collection
that did not exist that left a registry row with no documents' table. A
write that created it next, an upsert, found the row, took the collection
for existing, made no table, and failed with `WiredTiger error: WtError
{ code: 2, message: "the collection has no table" }`, depending on which
earlier tests had run on the server (`test_upsert_field_order_from_several_
equalities`, one run in six).
"""

from __future__ import annotations

import uuid
from typing import Any

import pytest

from tests.backlog.conftest import rust_mongo_server


@pytest.fixture
def moved_server(tmp_path: Any) -> Any:
    """A `secantusd-mdb` on which a `collMod` has moved an index."""
    with rust_mongo_server(tmp_path / "store") as client:
        db = client["moved"]
        db.drop_collection("seed")
        db["seed"].create_index("a", name="a_1")
        db["seed"].create_index("b", name="b_1")
        db.command("collMod", "seed", index={"name": "a_1", "prepareUnique": True})
        yield client


@pytest.mark.backlog_fixed("RM-10001")
def test_a_read_of_a_missing_collection_does_not_register_it(
    moved_server: Any, mongod: Any
) -> None:
    """A `find`, an `explain` and a `count` of a collection that does not
    exist leave it unlisted, and the upsert that then creates it works, on
    `mongod` and here."""
    for client in (mongod, moved_server):
        db = client["rm10001"]
        name = "c" + uuid.uuid4().hex[:10]
        assert list(db[name].find({"a": 1, "b": 2})) == []
        db.command("explain", {"find": name, "filter": {"a": 1, "b": 2}}, verbosity="queryPlanner")
        assert db[name].count_documents({"a": 1, "b": 2}) == 0
        assert db.list_collection_names() == [], client
        db[name].update_one({"a": 1, "b": 2}, {"$set": {"x": 1}}, upsert=True)
        assert db[name].count_documents({}) == 1
        assert db.list_collection_names() == [name]
        db.drop_collection(name)
