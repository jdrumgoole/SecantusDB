"""A value that changes its type and not its place in the order (`1.0` to `1`)
keeps its key in an index. An update that made such a change took the document
out of the index: a query by the field no longer found it."""

from __future__ import annotations

from typing import Any

import pytest
from bson import Decimal128, Int64
from pymongo.errors import DuplicateKeyError

CHANGES = {
    "double to int": (1.0, 1),
    "int to double": (1, 1.0),
    "int to long": (1, Int64(1)),
    "int to decimal": (1, Decimal128("1")),
    "zero to minus zero": (0.0, -0.0),
    "decimal of another scale": (Decimal128("1.0"), Decimal128("1.00")),
    "within an array": ([1, 2], [1.0, 2]),
    "one of two equals": ([1, 1.0], [1.0]),
    "within a document": ({"x": 1}, {"x": 1.0}),
}


@pytest.mark.parametrize("unique", [False, True])
@pytest.mark.parametrize("key", [[("a", 1)], [("a", -1), ("b", 1)], [("$**", 1)]])
@pytest.mark.parametrize("change", CHANGES)
def test_a_type_change_leaves_the_document_in_its_index(
    rust_mongo: Any, mongod: Any, change: str, key: list, unique: bool
) -> None:
    if unique and key[0][0] == "$**":
        pytest.skip("a wildcard index cannot be unique")
    before, after = CHANGES[change]

    def run(client: Any) -> list:
        coll = client["index_type_change"]["c"]
        coll.drop()
        coll.create_index(key, **({"unique": True} if unique else {}))
        coll.insert_many([{"_id": 0, "a": before, "b": 1}, {"_id": 1, "a": "other", "b": 1}])
        out = []
        updates = [{"$set": {"a": after}}, {"$set": {"a": before}}, {"a": after, "b": 1}]
        for update in updates:
            write = coll.update_one if "$set" in update else coll.replace_one
            write({"_id": 0}, update)
            found = [repr(d) for d in coll.find({"a": after})]
            covered = [repr(d) for d in coll.find({"a": after}, {"_id": 0, "a": 1})]
            valid = client["index_type_change"].command("validate", "c")
            out.append((found, covered, valid["valid"], valid["keysPerIndex"]))
        coll.delete_one({"_id": 0})
        valid = client["index_type_change"].command("validate", "c")
        return [*out, (coll.count_documents({}), valid["valid"], valid["keysPerIndex"])]

    got, want = run(rust_mongo), run(mongod)
    assert got == want
    assert [len(want[i][0]) for i in (0, 2)] == [1, 1]


def test_a_type_change_leaves_the_value_unique(rust_mongo: Any, mongod: Any) -> None:
    """With the entry gone, a unique index took a second document of the value."""

    def run(client: Any) -> tuple[str, int]:
        coll = client["index_type_change"]["u"]
        coll.drop()
        coll.create_index("a", unique=True)
        coll.insert_one({"_id": 0, "a": 1.0})
        coll.update_one({"_id": 0}, {"$set": {"a": 1}})
        with pytest.raises(DuplicateKeyError) as refused:
            coll.insert_one({"_id": 1, "a": 1})
        return str(refused.value.details["errmsg"]), coll.count_documents({})

    assert run(rust_mongo) == run(mongod)
