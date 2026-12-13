"""Found while fixing RM-915: what a clustered `_id` read still does otherwise.

Every answer is mongod's own, read live (8.2.11, 2026-12-01).
"""

from __future__ import annotations

import uuid
from typing import Any

import pytest
from bson import Binary, Code, Timestamp

_EN = {"locale": "en", "strength": 2}


def _db(client: Any, **options: Any) -> Any:
    db = client[f"cf_{uuid.uuid4().hex[:12]}"]
    db.create_collection("c", clusteredIndex={"key": {"_id": 1}, "unique": True}, **options)
    return db


def _win(db: Any, **fields: Any) -> dict:
    find = {"find": "c", **fields}
    e = db.command({"explain": find, "verbosity": "executionStats"})
    return {**e["queryPlanner"]["winningPlan"], "n": e["executionStats"]["nReturned"]}


@pytest.mark.backlog_fixed("RM-1037")
def test_a_matching_collation_bounds_the_scan_by_its_keys(rust_mongo: Any, mongod: Any) -> None:
    """Under the collection's own collation a clustered scan printed, and
    replayed, its ends as the strings themselves in binary order; mongod
    8.2.11 bounds it by their collation keys (`minRecord: ")\x01\x05"`).
    An `_id` of `{}`, which mongod's range takes too, is RM-948."""

    def read(client: Any) -> tuple:
        db = _db(client, collation=_EN)
        db.c.insert_many([{"_id": i} for i in ("a", "B", "c")])
        win = _win(db, filter={"_id": {"$gt": "a"}})
        return win["stage"], win.get("minRecord"), win.get("maxRecord"), win["n"]

    expected = read(mongod)
    assert expected == ("CLUSTERED_IXSCAN", ")\x01\x05", {}, 2), expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-1037")
@pytest.mark.parametrize(
    "flt",
    [{"$gte": "A"}, {"$lt": "C"}, {"$gt": "A", "$lte": "c"}, {"$in": ["A", "c"]}, {"$eq": "b"}],
    ids=["gte", "lt", "between", "in", "eq"],
)
def test_a_collated_clustered_read_explains_as_mongod(
    rust_mongo: Any, mongod: Any, flt: dict
) -> None:
    """Each end a collation key, the `""` that starts the string bracket as it
    is, and an `_id` lookup's `nReturned` under the collation (it was 0)."""

    def read(client: Any) -> tuple:
        db = _db(client, collation=_EN)
        db.c.insert_many([{"_id": i} for i in ("a", "B", "c", "D", 5)])
        win = _win(db, filter={"_id": flt})
        backward = _win(db, filter={"_id": flt}, sort={"_id": -1})
        return win, backward, [d["_id"] for d in db.c.find({"_id": flt})]

    assert read(rust_mongo) == read(mongod)


@pytest.mark.backlog_fixed("RM-1038")
@pytest.mark.parametrize(
    "value",
    [Binary(b"a", 5), Timestamp(1, 1), Code("f")],
    ids=["binary", "timestamp", "code"],
)
def test_a_comparison_of_any_type_bounds_the_scan(rust_mongo: Any, mongod: Any, value: Any) -> None:
    """A comparison of a clustered `_id` to a binary, a timestamp or code was
    a `COLLSCAN`; mongod 8.2.11 bounds it by the type's bracket."""

    def read(client: Any) -> tuple:
        db = _db(client)
        db.c.insert_one({"_id": 1})
        win = _win(db, filter={"_id": {"$gt": value}})
        return win["stage"], win.get("minRecord"), win.get("maxRecord")

    expected = read(mongod)
    assert expected[0] == "CLUSTERED_IXSCAN", expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-1039")
def test_a_collated_descending_sort_reads_as_mongod(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reads FORWARD, with no SORT, where the `_id` bounds hold
    no string under a collation the table does not have: the sort is taken
    as provided (`hasCompatibleCollation`) but the direction follows it only
    where the collations match (`determineClusteredScanDirection`). The
    answer is `[2, 3]` for `{_id: -1}`, and `limit: 2` takes the wrong end."""

    def read(client: Any) -> tuple:
        db = _db(client)
        db.c.insert_many([{"_id": i} for i in (1, 2, 3)])
        find = {"find": "c", "filter": {"_id": {"$gt": 1}}, "sort": {"_id": -1}, "collation": _EN}
        first = [d["_id"] for d in db.command(find)["cursor"]["firstBatch"]]
        limited = [d["_id"] for d in db.command({**find, "limit": 2})["cursor"]["firstBatch"]]
        win = _win(db, filter=find["filter"], sort=find["sort"], collation=_EN)
        return first, limited, win["stage"], win.get("direction"), win["n"]

    expected = read(mongod)
    assert expected[0] == [2, 3], expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-1040")
@pytest.mark.parametrize(("natural", "stage"), [(1, "CLUSTERED_IXSCAN"), (-1, "SORT")])
def test_a_natural_hint_on_a_bounded_scan_keeps_its_sort(
    rust_mongo: Any, mongod: Any, natural: int, stage: str
) -> None:
    """A ``$natural`` hint read the way the sort asks kept its sort; one read
    against it sorted, on mongod 8.2.11 and here."""

    def read(client: Any) -> str:
        db = _db(client)
        db.c.insert_many([{"_id": i} for i in (1, 2, 3)])
        hint = {"$natural": natural}
        return _win(db, filter={"_id": {"$gt": 1}}, sort={"_id": 1}, hint=hint)["stage"]

    expected = read(mongod)
    assert expected == stage, expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-1041")
@pytest.mark.parametrize("clustered", [True, False])
def test_explain_collates_a_string_inside_a_document(
    rust_mongo: Any, mongod: Any, clustered: bool
) -> None:
    """`explain` counted a collated compare to a document holding a string
    by code point; mongod 8.2.11 collates it, as the read does."""

    def read(client: Any) -> tuple:
        db = _db(client)
        if not clustered:
            db.drop_collection("c")
        field = "_id" if clustered else "v"
        db.c.insert_many([{field: i} for i in ({"a": "X"}, {"a": "x"}, {"b": 1})])
        find = {"filter": {field: {"$gte": {"a": "x"}}}, "collation": _EN}
        return _win(db, **find)["n"], len(db.command({"find": "c", **find})["cursor"]["firstBatch"])

    expected = read(mongod)
    assert expected == (2, 2), expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-1042")
@pytest.mark.parametrize("clustered", [True, False])
def test_a_collated_top_k_sort_leaves_ties_as_mongod(
    rust_mongo: Any, mongod: Any, clustered: bool
) -> None:
    """Fixed: mongod 8.2.11 answers ``["b", "B"]`` on macOS and Linux arm64
    alike, its top-k heap reordering the equal strings; this server kept them
    in arrival order until it ran the same heap (RM-860)."""

    def read(client: Any) -> list:
        db = _db(client)
        if not clustered:
            db.drop_collection("c")
        field = "_id" if clustered else "v"
        db.c.insert_many([{field: i} for i in ("B", "a", "b")])
        find = {"find": "c", "filter": {field: {"$in": ["a", "b"]}}, "collation": _EN}
        find.update(sort={field: -1}, limit=2)
        return [d[field] for d in db.command(find)["cursor"]["firstBatch"]]

    expected = read(mongod)
    assert sorted(expected) == ["B", "b"], expected
    assert read(rust_mongo) == expected
