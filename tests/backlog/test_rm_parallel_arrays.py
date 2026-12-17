"""An index over two fields that reach two different arrays: mongod's key
generator refuses the document with 171 `CannotIndexParallelArrays`, on a
build over existing data and on every write into a collection that already
has the index (measured 8.2.11, 2026-12-10).



The refusal is `BtreeKeyGenerator::_getKeysWithArray` (r8.2.11), the walk a
sort shares (`secantus_core::sort_key_refusal`); the message names the field
of the array met second, then of the one met first.
"""

from __future__ import annotations

import re
import time
from collections.abc import Callable
from typing import Any

import pytest
from pymongo import InsertOne, ReplaceOne, UpdateOne
from pymongo.errors import BulkWriteError, OperationFailure

pytestmark = [pytest.mark.mongod_live, pytest.mark.backlog_fixed("RM-1110")]

_P = {"a": [1, 2], "b": [3, 4]}


def _scrub(msg: str) -> str:
    msg = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "U", msg)
    msg = re.sub(r"durationMillis: \d+ms", "durationMillis: Nms", msg)
    return re.sub(r"ObjectId\('[0-9a-f]{24}'\)", "OID", msg)


def _answer(op: Callable[[], Any]) -> Any:
    try:
        op()
        return "ok"
    except BulkWriteError as e:
        w = e.details["writeErrors"][0]
        return ("bulk", w["index"], w["code"], _scrub(w["errmsg"]))
    except OperationFailure as e:
        return (e.code, _scrub((e.details or {}).get("errmsg", str(e))))


def _fresh(client: Any, name: str, docs: list[dict[str, Any]], *index: Any, **opts: Any) -> Any:
    coll = client.pa[name]
    coll.drop()
    if docs:
        coll.insert_many([dict(d) for d in docs])
    if index:
        coll.create_index(list(index), **opts)
    return coll


def _settled(client: Any) -> None:
    """Wait until mongod has finished aborting a failed index build.

    A two-phase build that fails on the primary does not clean itself up
    (`_cleanUpTwoPhaseAfterNonShutdownFailure`, r8.2.11): its builder thread
    signals the primary with `voteAbortIndexBuild`, which loops back and aborts
    the build from ANOTHER thread, killing the builder
    (`IndexBuildsCoordinatorMongod::_signalPrimaryForAbortAndWaitForExternalAbort`).
    The builder's promise, which `createIndexes` replies from, is set with the
    error as that kill lands, so the reply can reach the client while the abort
    still holds the unfinished `a_1_b_1` in the catalog: `listIndexes` then names
    it (CI run 49992170123, a Linux mongod 8.2.11; not seen on macOS in 300
    builds). The state is compared once no build or abort is running.
    """
    running = [
        {"$currentOp": {"allUsers": True, "idleConnections": False}},
        {
            "$match": {
                "$or": [
                    {"desc": {"$regex": "^IndexBuilds"}},
                    {"command.voteAbortIndexBuild": {"$exists": True}},
                    {"command.abortIndexBuild": {"$exists": True}},
                ]
            }
        },
    ]
    deadline = time.monotonic() + 30
    while list(client.admin.aggregate(running)):
        assert time.monotonic() < deadline, "mongod's index build abort did not finish"
        time.sleep(0.01)


def _state(coll: Any) -> Any:
    return (
        sorted(i["name"] for i in coll.list_indexes()),
        sorted(coll.find({}, {"_id": 0}).sort("_id"), key=repr),
    )


# (label, documents present, key pattern, index options)
_BUILDS = [
    ("compound", [_P], [("a", 1), ("b", 1)], {}),
    ("second document", [{"a": 1, "b": 2}, _P], [("a", 1), ("b", 1)], {}),
    ("descending", [_P], [("a", 1), ("b", -1)], {}),
    ("reversed", [_P], [("b", 1), ("a", 1)], {}),
    ("third field", [{"a": [1], "b": [2], "c": 1}], [("a", 1), ("c", 1), ("b", 1)], {}),
    ("empty arrays", [{"a": [], "b": []}], [("a", 1), ("b", 1)], {}),
    ("subdocuments", [{"a": {"x": [1], "y": [2]}}], [("a.x", 1), ("a.y", 1)], {}),
    ("one array", [{"a": [{"x": 1, "y": 2}, {"x": 3, "y": 4}]}], [("a.x", 1), ("a.y", 1)], {}),
    ("inner arrays", [{"a": [{"x": [1], "y": [2]}]}], [("a.x", 1), ("a.y", 1)], {}),
    ("two paths", [{"a": [{"x": 1}], "b": [{"y": 1}]}], [("a.x", 1), ("b.y", 1)], {}),
    ("same array", [{"a": [{"x": 1}]}], [("a", 1), ("a.x", 1)], {}),
    ("positional", [_P], [("a.0", 1), ("b.0", 1)], {}),
    ("nested array", [{"a": [[1], [2]], "b": [3]}], [("a", 1), ("b", 1)], {}),
    ("unique", [_P], [("a", 1), ("b", 1)], {"unique": True}),
    ("collation", [_P], [("a", 1), ("b", 1)], {"collation": {"locale": "en"}}),
    ("partial, in", [dict(_P, c=1)], [("a", 1), ("b", 1)], {"partialFilterExpression": {"c": 1}}),
    ("partial, out", [_P], [("a", 1), ("b", 1)], {"partialFilterExpression": {"c": 1}}),
    ("across documents", [{"a": [1, 2], "b": 1}, {"a": 1, "b": [1, 2]}], [("a", 1), ("b", 1)], {}),
    (
        "beside a 2dsphere",
        [{"loc": {"type": "Point", "coordinates": [1, 2]}, "a": [1, 2], "b": [1, 2]}],
        [("loc", "2dsphere"), ("a", 1), ("b", 1)],
        {},
    ),
    ("beside another field", [{"loc": [1, 2], "a": [1], "b": [2]}], [("a", 1), ("b", 1)], {}),
]


@pytest.mark.parametrize("label,docs,spec,opts", _BUILDS, ids=[b[0] for b in _BUILDS])
def test_a_build_over_parallel_arrays_fails_171(
    rust_mongo: Any, mongod_rs: Any, label: str, docs: Any, spec: Any, opts: Any
) -> None:
    def build(client: Any, wait: bool) -> Any:
        coll = _fresh(client, "build", docs)
        answer = _answer(lambda: coll.create_index(spec, **opts))
        if wait:
            _settled(client)
        return answer, _state(coll)

    assert build(rust_mongo, False) == build(mongod_rs, True)


def test_createindexes_with_a_bad_index_leaves_none_of_them(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    from pymongo import IndexModel

    def build(client: Any, wait: bool) -> Any:
        coll = _fresh(client, "many", [_P])
        got = _answer(
            lambda: coll.create_indexes([IndexModel([("x", 1)]), IndexModel([("a", 1), ("b", 1)])])
        )
        if wait:
            _settled(client)
        return got, _state(coll)

    assert build(rust_mongo, False) == build(mongod_rs, True)


def _ops(coll: Any) -> list[tuple[str, Callable[[], Any]]]:
    """Writes of a parallel-array document, each against `coll` as it stands."""
    return [
        ("insert", lambda: coll.insert_one(dict(_P))),
        ("insert many", lambda: coll.insert_many([{"a": 1, "b": 1}, dict(_P), {"a": 2, "b": 2}])),
        (
            "insert many unordered",
            lambda: coll.insert_many([{"a": 1, "b": 1}, dict(_P), {"a": 2, "b": 2}], ordered=False),
        ),
        ("update", lambda: coll.update_one({"_id": 1}, {"$set": {"a": [1, 2], "b": [3, 4]}})),
        ("update the second", lambda: coll.update_one({"_id": 2}, {"$set": {"b": [1, 2]}})),
        (
            "pipeline update",
            lambda: coll.update_one({"_id": 1}, [{"$set": {"a": [1, 2], "b": [3, 4]}}]),
        ),
        ("replace", lambda: coll.replace_one({"_id": 1}, {"a": [1], "b": [2]})),
        (
            "upsert",
            lambda: coll.update_one({"_id": 9}, {"$set": {"a": [1], "b": [2]}}, upsert=True),
        ),
        (
            "upsert replace",
            lambda: coll.replace_one({"_id": 10}, {"a": [1], "b": [2]}, upsert=True),
        ),
        (
            "findAndModify update",
            lambda: coll.find_one_and_update({"_id": 1}, {"$set": {"a": [1, 2], "b": [3, 4]}}),
        ),
        (
            "findAndModify replace",
            lambda: coll.find_one_and_replace({"_id": 1}, {"a": [1, 2], "b": [3, 4]}),
        ),
        (
            "findAndModify upsert",
            lambda: coll.find_one_and_update(
                {"_id": 11}, {"$set": {"a": [1], "b": [2]}}, upsert=True
            ),
        ),
        (
            "bulk",
            lambda: coll.bulk_write(
                [
                    InsertOne({"_id": 20, "a": 1, "b": 1}),
                    InsertOne({"_id": 21, "a": [1], "b": [2]}),
                    InsertOne({"_id": 22}),
                ]
            ),
        ),
        (
            "bulk unordered",
            lambda: coll.bulk_write(
                [InsertOne({"_id": 30, "a": [1], "b": [2]}), InsertOne({"_id": 31})], ordered=False
            ),
        ),
        (
            "bulk update",
            lambda: coll.bulk_write([UpdateOne({"_id": 2}, {"$set": {"a": [1], "b": [1]}})]),
        ),
        ("bulk replace", lambda: coll.bulk_write([ReplaceOne({"_id": 2}, {"a": [1], "b": [1]})])),
    ]


_WRITES = [
    "insert",
    "insert many",
    "insert many unordered",
    "update",
    "update the second",
    "pipeline update",
    "replace",
    "upsert",
    "upsert replace",
    "findAndModify update",
    "findAndModify replace",
    "findAndModify upsert",
    "bulk",
    "bulk unordered",
    "bulk update",
    "bulk replace",
]


@pytest.mark.parametrize("write", _WRITES)
def test_a_write_of_parallel_arrays_into_an_indexed_collection_fails_171(
    rust_mongo: Any, mongod_rs: Any, write: str
) -> None:
    def run(client: Any) -> Any:
        coll = _fresh(
            client,
            "write",
            [{"_id": 1, "a": 1, "b": 1}, {"_id": 2, "a": [1, 2], "b": 1}],
            ("a", 1),
            ("b", 1),
        )
        op = dict(_ops(coll))[write]
        return _answer(op), _state(coll)

    assert run(rust_mongo) == run(mongod_rs)


_MULTIKEY_SHAPES = [
    ("subdocuments", ("s.x", 1), ("s.y", 1), {"s": {"x": [1], "y": [2]}}),
    ("one array of documents", ("s.x", 1), ("s.y", 1), {"s": [{"x": 1, "y": 2}, {"x": 3, "y": 4}]}),
    ("inner arrays", ("s.x", 1), ("s.y", 1), {"s": [{"x": [1], "y": 2}]}),
    (
        "arrays in two elements",
        ("s.x", 1),
        ("s.y", 1),
        {"s": [{"x": [1], "y": 2}, {"x": 3, "y": [4]}]},
    ),
    ("same element", ("a.b", 1), ("a.c", 1), {"a": [{"b": [1], "c": [2]}]}),
    ("two elements", ("a.b", 1), ("a.c", 1), {"a": [{"b": [1]}, {"c": [2]}]}),
    ("names, nested first", ("x.y", 1), ("z", 1), {"x": {"y": [1]}, "z": [2]}),
    ("names, nested second", ("z", 1), ("x.y", 1), {"x": {"y": [1]}, "z": [2]}),
    ("names, both nested", ("x.y", 1), ("z.w", 1), {"x": [{"y": 1}], "z": [{"w": 2}]}),
    ("names, array in array", ("x.y", 1), ("z.w", 1), {"x": [[1]], "z": [{"w": 2}]}),
    ("positional beside path", ("a.0", 1), ("a.b", 1), {"a": [{"b": [1]}, {"b": [2]}]}),
    ("ambiguous", ("x.0", 1), ("y", 1), {"x": [{"a": 5}, {"0": 6}], "y": 1}),
]


@pytest.mark.parametrize(
    "label,first,second,document", _MULTIKEY_SHAPES, ids=[s[0] for s in _MULTIKEY_SHAPES]
)
def test_the_refusal_names_the_fields_as_mongod_does(
    rust_mongo: Any, mongod_rs: Any, label: str, first: Any, second: Any, document: Any
) -> None:
    def run(client: Any) -> Any:
        coll = _fresh(client, "names", [], first, second)
        return _answer(lambda: coll.insert_one(dict(document))), coll.count_documents({})

    assert run(rust_mongo) == run(mongod_rs)


def test_a_sparse_or_partial_index_refuses_only_what_it_holds(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    def run(client: Any) -> Any:
        sparse = _fresh(client, "sparse", [], ("a", 1), ("b", 1), sparse=True)
        partial = _fresh(
            client, "partial", [], ("a", 1), ("b", 1), partialFilterExpression={"c": 1}
        )
        return (
            _answer(lambda: sparse.insert_one(dict(_P))),
            _answer(lambda: partial.insert_one(dict(_P))),
            _answer(lambda: partial.insert_one(dict(_P, c=1))),
            partial.count_documents({}),
        )

    assert run(rust_mongo) == run(mongod_rs)


def test_a_partial_filter_spares_a_document_the_key_checks(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> Any:
        hashed = _fresh(
            client, "ph", [], ("a", "hashed"), ("b", 1), partialFilterExpression={"c": 1}
        )
        return (
            _answer(lambda: hashed.insert_one({"a": [1], "b": 1})),
            _answer(lambda: hashed.insert_one({"a": [1], "b": 1, "c": 1})),
            hashed.count_documents({}),
        )

    assert run(rust_mongo) == run(mongod_rs)


def test_a_transaction_refuses_parallel_arrays(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> Any:
        coll = _fresh(client, "txn", [{"_id": 1, "a": 1, "b": 1}], ("a", 1), ("b", 1))
        with client.start_session() as s:
            s.start_transaction()
            first = _answer(lambda: coll.insert_one(dict(_P), session=s))
            # The refusal aborts the transaction: a statement after it finds none.
            second = _answer(lambda: coll.update_one({"_id": 1}, {"$set": {"b": 2}}, session=s))
            third = _answer(s.commit_transaction)
        return first, second, third, _state(coll)

    assert run(rust_mongo) == run(mongod_rs)


def test_a_transaction_commits_what_is_not_parallel(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> Any:
        coll = _fresh(client, "txn_ok", [], ("a", 1), ("b", 1))
        with client.start_session() as s:
            s.start_transaction()
            first = _answer(lambda: coll.insert_one({"a": [1, 2], "b": 1}, session=s))
            second = _answer(lambda: coll.update_one({"b": 1}, {"$set": {"b": [3]}}, session=s))
            third = _answer(s.commit_transaction)
        return first, second, third, _state(coll)

    assert run(rust_mongo) == run(mongod_rs)
