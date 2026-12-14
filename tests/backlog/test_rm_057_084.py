"""Gap tests for `tasks/backlog-rust-mongodb.md`, RM-057 to RM-084.

The reference is mongod 8.2.11, asked live: a standalone (`mongod`) or a
one-member replica set of this module's own (`mongod_rs`) where the item
needs transactions or change streams. The Rust server is `secantusd-mdb`
(`rust_mongo`), which always advertises itself as a replica-set primary.
"""

from __future__ import annotations

import contextlib
import json
import re
import shutil
import subprocess
import threading
import time
import uuid
from collections.abc import Iterator
from typing import Any

import pymongo
import pytest
from bson import Binary, Int64, Timestamp
from pymongo.errors import OperationFailure

from tests.backlog.conftest import _RS_BANNER, RS_BINARY, drain_output, mongo_answer
from tests.backlog.opdebug import no_timed_yields_on
from tests.server_pipes import watch_server

# ------------------------------------------------------------- fixtures --


@pytest.fixture(autouse=True)
def no_timed_yields_beside_mongod(request: pytest.FixtureRequest) -> Iterator[None]:
    """A test that compares `rust_mongo` with `mongod` runs neither with
    time-based plan yields on. An `executionStats` tree reports each stage's
    `saveState` / `restoreState`, and an executor yields once its work has
    run past `internalQueryExecYieldPeriodMS` (10 ms): under load mongod
    yielded once on a group over an index (one save and restore on every
    stage) where this server, quicker, made none -- a different case on each
    run of the suite at six workers. Both are set to a period out of reach,
    as `mongod_rs_no_yield` and `rust_mongo` are (RM-1085)."""
    names = request.fixturenames
    if "mongod" not in names or "rust_mongo" not in names:
        yield
        return
    with no_timed_yields_on(
        request.getfixturevalue("rust_mongo"), request.getfixturevalue("mongod")
    ):
        yield


@pytest.fixture(scope="module")
def mongod_rs() -> Iterator[Any]:
    """A one-member replica set (mongod 8.2.11): the reference for
    transactions, change streams and `$$CLUSTER_TIME`."""
    from tests.mongod_reference import MONGOD, _start_mongod, _stop_mongod

    assert MONGOD, "no mongod on PATH: the reference server is required"
    proc, uri, dbpath = _start_mongod(extra_args=("--replSet", "rs0"))
    hostport = uri.split("//", 1)[1].rstrip("/")
    try:
        direct = pymongo.MongoClient(uri, directConnection=True, serverSelectionTimeoutMS=10_000)
        direct.admin.command(
            "replSetInitiate", {"_id": "rs0", "members": [{"_id": 0, "host": hostport}]}
        )
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if direct.admin.command("hello").get("isWritablePrimary"):
                break
            time.sleep(0.25)
        else:
            raise AssertionError("mongod replica set did not elect a primary")
        direct.close()
        client = pymongo.MongoClient(
            f"mongodb://{hostport}/?replicaSet=rs0", serverSelectionTimeoutMS=10_000
        )
        yield client
        client.close()
    finally:
        _stop_mongod(proc, dbpath)


@contextlib.contextmanager
def fresh_rust(tmp_path: Any) -> Iterator[Any]:
    """A `secantusd-mdb` nobody has written to yet."""
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built"
    proc = subprocess.Popen(
        [str(RS_BINARY), "--port", "0", "--storage-path", str(tmp_path / "store")],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    watch_server(proc, str(tmp_path / "store"))
    try:
        assert proc.stdout is not None
        m = _RS_BANNER.search(proc.stdout.readline())
        assert m, "secantusd-mdb did not start"
        drain_output(proc)
        client = pymongo.MongoClient(
            host=m.group(1), port=int(m.group(2)), serverSelectionTimeoutMS=10_000
        )
        yield client
        client.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(tmp_path / "store", ignore_errors=True)


def _name() -> str:
    return "c" + uuid.uuid4().hex[:10]


def code_of(answer: tuple) -> tuple:
    """`("ok",)` or `("err", code)`: the outcome without the wording."""
    return answer[:2] if answer[0] == "err" else ("ok",)


def strip_ids(docs: list[dict]) -> list[dict]:
    return [{k: v for k, v in d.items() if k != "_id"} for d in docs]


# ------------------------------------------------- 7.080 plan order (057) --


def _txn_order(client: Any) -> list:
    db = client["rm057"]
    c = db[_name()]
    c.insert_many([{"_id": 10, "a": 5}, {"_id": 11, "a": 0}])
    c.create_index("a")
    with client.start_session() as s, s.start_transaction():
        c.insert_many([{"_id": 1, "a": 3}, {"_id": 2, "a": 1}, {"_id": 3, "a": 2}], session=s)
        c.update_one({"_id": 10}, {"$set": {"a": -1}}, session=s)
        out = [d["_id"] for d in c.find({"a": {"$gte": -5}}, session=s)]
        s.abort_transaction()
    return out


@pytest.mark.backlog_fixed("RM-057")
def test_order_under_a_transactions_own_writes(rust_mongo: Any, mongod_rs: Any) -> None:
    """A `find` inside a transaction over its own uncommitted writes returns
    them in the order of the index the plan reads, as mongod 8.2.11 does."""
    assert _txn_order(rust_mongo) == _txn_order(mongod_rs)


def _capped_order(client: Any) -> list:
    db = client["rm057"]
    name = _name()
    db.create_collection(name, capped=True, size=4096, max=4)
    c = db[name]
    c.create_index("a")
    c.insert_many([{"_id": i, "a": a} for i, a in enumerate([4, 2, 9, 1, 7, 3])])
    return [
        [d["_id"] for d in c.find({"a": {"$gt": 0}})],
        [d["_id"] for d in c.find({"a": {"$lt": 8}}).limit(2)],
        [d["_id"] for d in c.find()],
    ]


@pytest.mark.backlog_fixed("RM-057")
def test_order_on_a_capped_collection(rust_mongo: Any, mongod: Any) -> None:
    """A capped collection with an index: the order a range query returns,
    with and without a limit, and the natural order -- as mongod 8.2.11."""
    assert _capped_order(rust_mongo) == _capped_order(mongod)


# ------------------------------------------ 7.077 update / findAndModify --


def _upsert_order(client: Any, query: dict) -> list:
    c = client["rm059"][_name()]
    c.update_one(query, {"$set": {"x": 1}}, upsert=True)
    return list(c.find_one({}, {"_id": 0}).keys())


# The four orders absl's `flat_hash_map` can give four fields inserted a, b,
# c, d (mongod inserts the equalities in the canonical query's order, sorted
# by path): the table grows 1 -> 3 -> 7 slots, each growth moves every field
# up a slot and puts the new one first or last on one bit of its hash.
_ABSL_FOUR = {
    ("b", "a", "c", "d", "x"),
    ("d", "b", "a", "c", "x"),
    ("c", "a", "b", "d", "x"),
    ("d", "c", "a", "b", "x"),
}
# Whether b and d each go first is one hash bit xor the table seed's low
# bit; the xor of the two hash bits is fixed for a process, so one process
# only ever gives one of these pairs.
_ABSL_PAIRS = (
    {("b", "a", "c", "d", "x"), ("d", "c", "a", "b", "x")},
    {("c", "a", "b", "d", "x"), ("d", "b", "a", "c", "x")},
)


@pytest.mark.backlog_fixed("RM-059")
def test_upsert_field_order_from_several_equalities(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 seeds an upsert's fields in the order its
    `EqualityMatches`, an absl `flat_hash_map`, iterates the query's
    equalities, and absl seeds that order per process and per table
    (measured 2026-11-12 on three processes: each gave both orders of one
    pair below, and an explicit `$and` written d, c, b, a gave the same
    orders as `{a, b, c, d}`). No fixed order can equal a given mongod's, so
    this asks what mongod guarantees: every order is one of the four absl
    can give, one process gives one pair of them, and the order is not
    fixed. This server sorted the fields; it now models absl's hash and
    table (`secantus_core::absl_hash`)."""
    for q in (
        {"a": 1, "b": 2, "c": 3, "d": 4},
        {"d": 1, "c": 2, "b": 3, "a": 4},
        {"$and": [{"d": 1}, {"c": 2}, {"b": 3}, {"a": 4}]},
    ):
        for client in (mongod, rust_mongo):
            # 40 upserts: at an even split of a pair, a sample showing only
            # one of its orders is a 2**-39 chance; 12 gave ~1 in 2,000 per
            # check and failed PR #2863 (2026-11-18).
            seen = {tuple(_upsert_order(client, q)) for _ in range(40)}
            assert seen <= _ABSL_FOUR, (client, q, seen)
            assert any(seen <= pair for pair in _ABSL_PAIRS), (client, q, seen)
            # Not `len(seen) == 2`: both servers keep one connection's seed
            # parity for runs (RM-721), so a sample may show one order.


@pytest.mark.backlog_fixed("RM-060")
def test_where_in_an_update_query(rust_mongo: Any) -> None:
    """`$where` in an update's query is refused as a `--noscripting` mongod
    8.2.11 refuses it (measured 2026-10-20): the statement's write error,
    6108304. No JavaScript engine is built (scope decision, Joe 2026-10-16)."""
    c = rust_mongo["rm060"][_name()]
    c.insert_one({"_id": 1, "a": 1})
    reply = c.database.command(
        "update", c.name, updates=[{"q": {"$where": "this.a == 1"}, "u": {"$set": {"b": 1}}}]
    )
    assert reply["n"] == 0
    assert [(e["code"], e["errmsg"]) for e in reply["writeErrors"]] == [
        (6108304, "no globalScriptEngine in $where parsing")
    ]


def _text_update(client: Any) -> tuple:
    c = client["rm061"][_name()]
    c.insert_one({"_id": 1, "t": "hello"})
    return mongo_answer(lambda: c.update_one({"$text": {"$search": "hello"}}, {"$set": {"b": 1}}))


@pytest.mark.backlog_fixed("RM-061")
def test_text_in_an_update_query_without_a_text_index(rust_mongo: Any) -> None:
    """mongod 8.2.11: `27 IndexNotFound`, `text index required for $text query`."""
    assert _text_update(rust_mongo) == ("err", 27, "text index required for $text query")


def _cluster_time_update(client: Any) -> tuple:
    c = client["rm062"][_name()]
    c.insert_one({"_id": 1})
    ans = mongo_answer(
        lambda: c.update_one({"_id": 1}, [{"$set": {"t": "$$CLUSTER_TIME"}}]).modified_count
    )
    if ans[0] == "err":
        return code_of(ans)
    return (ans, type(c.find_one({"_id": 1}).get("t")).__name__)


@pytest.mark.backlog_fixed("RM-062")
def test_cluster_time_in_a_pipeline_update(rust_mongo: Any, mongod_rs: Any) -> None:
    """On a replica set mongod 8.2.11 sets the field to the operation's
    cluster time, a Timestamp."""
    expected = _cluster_time_update(mongod_rs)
    assert expected == (("ok", 1), Timestamp.__name__)
    assert _cluster_time_update(rust_mongo) == expected


def _replace_with_scalar(client: Any) -> tuple:
    c = client["rm063"][_name()]
    c.insert_one({"_id": 1, "a": 5, "b": {"c": 1}, "d": "x"})
    return mongo_answer(lambda: c.update_one({"_id": 1}, [{"$replaceWith": "$a"}]))


@pytest.mark.backlog_fixed("RM-063")
def test_replace_with_a_non_document_in_an_update(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 prints the whole input document in the 40228 message."""
    assert _replace_with_scalar(rust_mongo) == _replace_with_scalar(mongod)


def _current_date_missing_coll(client: Any) -> tuple:
    c = client["rm065"][_name()]
    return code_of(mongo_answer(lambda: c.update_one({}, {"$currentDate": {"a": "bad"}})))


@pytest.mark.backlog_fixed("RM-065")
def test_current_date_parse_error_on_a_missing_collection(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reports the `$currentDate` parse error even when the
    collection does not exist."""
    expected = _current_date_missing_coll(mongod)
    assert expected[0] == "err"
    assert _current_date_missing_coll(rust_mongo) == expected


_UNMATCHED_UPDATES = [
    {"$inc": {"a": "x"}},
    {"$mul": {"a": [1]}},
    {"$rename": {"a": 1}},
    {"$rename": {"a.$": "b"}},
    {"$currentDate": {"a": {"x": 1}}},
    {"$bit": {"a": {"nand": 1}}},
    {"$pop": {"a": 2}},
    {"$addToSet": {"a": {"$each": 1}}},
    {"$push": {"a": {"$each": [1], "$sort": 2}}},
    {"$min": {"a": 1}, "$max": {"a": 2}},
    {"$set": {"_id": 5}},
]


def _unmatched_update_errors(client: Any, seed: bool) -> list:
    db = client["rm065"]
    name = _name()
    if seed:
        db[name].insert_one({"z": 1})
    out = []
    for u in _UNMATCHED_UPDATES:
        r = db.command("update", name, updates=[{"q": {"nomatch": 1}, "u": u}], check=False)
        f = db.command("findAndModify", name, query={"nomatch": 1}, update=u, check=False)
        out.append(
            (
                [(e["code"], e["errmsg"]) for e in r.get("writeErrors", [])],
                (f.get("ok"), f.get("code"), f.get("errmsg")),
            )
        )
    return out


@pytest.mark.backlog_fixed("RM-065")
@pytest.mark.parametrize("seed", [False, True], ids=["missing-collection", "no-match"])
def test_update_parse_errors_without_a_match(rust_mongo: Any, mongod: Any, seed: bool) -> None:
    """mongod 8.2.11 reports an update's parse-time operand errors -- `$inc`
    of a string, `$rename` to a number, `$pop: 2`, ... -- whether or not a
    document matches, on `update` and `findAndModify` alike. The Rust server
    reported them only once a document reached the engine."""
    assert _unmatched_update_errors(rust_mongo, seed) == _unmatched_update_errors(mongod, seed)


# ------------------------------------------------------- 7.076 DDL/admin --


@pytest.mark.backlog_fixed("RM-066")
def test_list_databases_always_has_admin_and_config(tmp_path: Any, mongod: Any) -> None:
    """A fresh mongod 8.2.11 lists `admin`, `config` and `local`.

    mongod creates `config.system.sessions` from its session refresh just
    after it starts, so a check made as it comes up can find `config` not
    there yet: under a loaded gate it failed 6 of 24 runs (2026-11-07). The
    reference is given until its database appears; this server creates it
    before it listens, and is asked at once."""
    wanted = {"admin", "config", "local"}
    deadline = time.monotonic() + 30
    while not wanted <= set(mongod.list_database_names()) and time.monotonic() < deadline:
        time.sleep(0.1)
    assert wanted <= set(mongod.list_database_names())
    with fresh_rust(tmp_path) as client:
        assert {"admin", "config", "local"} <= set(client.list_database_names())


def _unique_conversion_keys(client: Any) -> list:
    db = client["rm067"]
    name = _name()
    c = db[name]
    c.insert_one({"t": 1})
    c.create_index("t", expireAfterSeconds=100)
    db.command("collMod", name, index={"keyPattern": {"t": 1}, "prepareUnique": True})
    db.command("collMod", name, index={"keyPattern": {"t": 1}, "unique": True})
    (ix,) = [i for i in c.list_indexes() if i["name"] == "t_1"]
    return list(ix.keys())


@pytest.mark.backlog_fixed("RM-067")
def test_list_indexes_key_order_after_conversion_to_unique(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists `unique` before `expireAfterSeconds`."""
    assert _unique_conversion_keys(rust_mongo) == _unique_conversion_keys(mongod)


@pytest.mark.backlog_fixed("RM-068")
def test_db_stats_reports_the_filesystem(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reports the filesystem's used and total bytes, both > 0."""
    for client in (mongod, rust_mongo):
        db = client["rm068"]
        db[_name()].insert_one({"a": 1})
        s = db.command("dbStats")
        assert (s.get("fsUsedSize", 0) > 0, s.get("fsTotalSize", 0) > 0) == (True, True)


# ---------------------------------------------------------- 7.075 explain --


def _rejected_plans(client: Any) -> int:
    c = client["rm070"][_name()]
    c.insert_many([{"a": i % 7, "b": i % 5} for i in range(50)])
    c.create_index("a")
    c.create_index("b")
    ex = c.find({"a": 1, "b": 1}).explain()
    return len(ex["queryPlanner"]["rejectedPlans"])


@pytest.mark.backlog_fixed("RM-070")
def test_explain_reports_rejected_plans(rust_mongo: Any, mongod: Any) -> None:
    """With an index on each of two equalities, mongod 8.2.11 reports the
    plans it rejected (2: the other index, and their intersection)."""
    assert _rejected_plans(rust_mongo) == _rejected_plans(mongod)


def _uuid_text(db: Any, name: str) -> str:
    raw = next(c for c in db.list_collections() if c["name"] == name)["info"]["uuid"]
    return str(raw.as_uuid() if hasattr(raw, "as_uuid") else raw)


def _group_explain(client: Any) -> Any:
    db = client["rm071"]
    name = _name()
    db[name].insert_many([{"a": i % 3, "b": i} for i in range(10)])
    db.m.insert_one({"a": 1})
    uuid_ = _uuid_text(db, name)
    m_uuid = _uuid_text(db, "m")
    out = []
    for pipeline in [
        [{"$match": {"b": {"$gt": 3}}}, {"$group": {"_id": "$a"}}],
        [{"$lookup": {"from": "m", "localField": "a", "foreignField": "a", "as": "j"}}],
    ]:
        ex = db.command("aggregate", name, pipeline=pipeline, explain=True)
        planner = ex.get("queryPlanner") or ex["stages"][0]["$cursor"]["queryPlanner"]
        plan = str(planner["winningPlan"]).replace(uuid_, "<uuid>").replace(m_uuid, "<m-uuid>")
        out.append((ex.get("explainVersion"), plan))
    return out


@pytest.mark.backlog_fixed("RM-071")
def test_explain_of_a_group_pushed_into_the_query(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 explains a pushed-down `$group` behind a filter, and a
    pushed-down `$lookup`, as the slot-based plan it runs (`explainVersion`
    "2", `queryPlan` and `slotBasedPlan`). Both did by 2026-12-07; the test
    then still failed only on the foreign collection's random UUID in the
    `$lookup`'s slot-based plan, which it now normalises."""
    assert _group_explain(rust_mongo) == _group_explain(mongod)


def _sbe_stage_versions(client: Any, pipeline: list[Any]) -> Any:
    db = client["rm071s"]
    name = _name()
    db[name].insert_many([{"a": i % 3, "b": i, "r": [i, i + 1]} for i in range(10)])
    ex = db.command("aggregate", name, pipeline=pipeline, explain=True)
    stages = ex.get("stages") or [{}]
    plan = stages[0].get("$cursor", {}).get("queryPlanner", {}).get("winningPlan", {})
    sbe = plan.get("slotBasedPlan", {}).get("stages", "")
    return (
        ex.get("explainVersion"),
        plan.get("queryPlan"),
        sbe.replace(_uuid_text(db, name), "<uuid>"),
        stages[1:],
    )


@pytest.mark.backlog_fixed("RM-071")
def test_explain_of_sort_by_count_in_sbe(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 runs the `$group` a `$sortByCount` expands into in SBE
    (`explainVersion` "2", `count()` converted to int32) and keeps its
    `$sort` classic behind the `$cursor`. Fixed 2026-12-09."""
    pipeline = [{"$sortByCount": "$a"}]
    assert _sbe_stage_versions(rust_mongo, pipeline) == _sbe_stage_versions(mongod, pipeline)


def _sbe_bucket(client: Any, pipeline: list[Any], verbosity: str, strings: bool = True) -> Any:
    """A `$bucket`'s explain, with the collection's UUID taken out and what
    only a clock changes."""
    db = client["rm071b"]
    name = _name()
    db[name].insert_many(
        [{"a": i, "b": i % 7, "d": {"e": i % 5}, "s": f"x{i % 4}"} for i in range(30)]
        + [{"a": 1}, {"a": 1, "b": None}, {"a": 2, "b": "str"} if strings else {"a": 2}]
        + [{"a": 3, "b": 2.5}]
    )
    uuid_ = _uuid_text(db, name)
    ex = db.command(
        {"explain": {"aggregate": name, "pipeline": pipeline, "cursor": {}}, "verbosity": verbosity}
    )

    def clean(x: Any) -> Any:
        if isinstance(x, dict):
            skip = {"serverInfo", "serverParameters", "command", "queryShapeHash"}
            skip |= {"executionTimeMillis", "executionTimeMillisEstimate", "ok"}
            skip |= {"$clusterTime", "operationTime", "optimizationTimeMillis"}
            return {k: clean(v) for k, v in x.items() if k not in skip}
        if isinstance(x, list):
            return [clean(v) for v in x]
        return x.replace(uuid_, "<uuid>").replace(name, "<coll>") if isinstance(x, str) else x

    return clean(ex)


_BUCKETS = [
    {"groupBy": "$b", "boundaries": [0, 3, 7], "default": "o"},
    {"groupBy": "$b", "boundaries": [0, 3, 7, 20], "default": 99},
    {"groupBy": "$b", "boundaries": [0.5, 3, 7.5], "default": "o"},
    {"groupBy": "$d.e", "boundaries": [0, 3, 7], "default": "o"},
    {"groupBy": "$s", "boundaries": ["a", "x2", "z"], "default": "zz"},
    {"groupBy": "$a", "boundaries": [0, 10, 50]},
    {
        "groupBy": "$b",
        "boundaries": [0, 3, 7],
        "default": "o",
        "output": {"n": {"$sum": 1}, "t": {"$sum": "$a"}, "m": {"$avg": "$a"}},
    },
]


@pytest.mark.backlog_fixed("RM-071")
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("bucket", _BUCKETS, ids=lambda b: str(b)[:60])
def test_explain_of_bucket_in_sbe(
    rust_mongo: Any, mongod: Any, bucket: dict, verbosity: str
) -> None:
    """mongod 8.2.11 runs a `$bucket` in SBE (`explainVersion` "2"): the
    `$group` on a `$switch` of its boundaries, each case a three-way
    comparison with the fallback for a missing field, `fail(7158303)` when
    no `default` is named, then the `$sort` on `_id` classic behind the
    `$cursor` with the memory its `$group` and `$sort` counted. Fixed
    2026-12-13."""
    pipeline = [{"$bucket": bucket}]
    assert _sbe_bucket(rust_mongo, pipeline, verbosity) == _sbe_bucket(mongod, pipeline, verbosity)


@pytest.mark.backlog_fixed("RM-071")
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize(
    "group_by",
    [
        {"$add": ["$b", 1]},
        {"$add": [1, "$b"]},
        {"$add": ["$a", "$b"]},
        {"$add": ["$b", 1, 2]},
        {"$add": ["$a", "$b", 1]},
        {"$add": ["$a", "$b", "$a"]},
        {"$add": ["$a", "$b", "$a", "$b", "$a"]},
        {"$add": ["$b", 0.5]},
        {"$multiply": ["$b", 2]},
        {"$multiply": [2, "$b"]},
        {"$multiply": ["$a", "$b"]},
        {"$multiply": ["$a", "$b", 2]},
        {"$multiply": ["$a", "$b", "$a", "$b"]},
        {"$multiply": ["$b"]},
        {"$multiply": ["$b", 1.5]},
    ],
    ids=[
        "b+1",
        "1+b",
        "a+b",
        "b+1+2",
        "a+b+1",
        "a+b+a",
        "five",
        "b+0.5",
        "b*2",
        "2*b",
        "a*b",
        "a*b*2",
        "four",
        "b*",
        "b*1.5",
    ],
)
def test_explain_of_a_bucket_over_an_expression_in_sbe(
    rust_mongo: Any, mongod: Any, group_by: dict, verbosity: str
) -> None:
    """A `$bucket` whose `groupBy` is an `$add` or a `$multiply` of fields
    and numbers: the expression is compiled as `ExpressionAdd`'s and
    `ExpressionMultiply`'s fast paths are (a null or type check per field
    operand, balanced over the operands), under the `$switch` the `$bucket`
    makes. Fixed 2026-12-14."""
    pipeline = [{"$bucket": {"groupBy": group_by, "boundaries": [0, 3, 8], "default": "o"}}]
    # A string in a sum is an error on both servers, and an `$add` runs
    # when the plan does.
    strings = verbosity != "executionStats"
    assert _sbe_bucket(rust_mongo, pipeline, verbosity, strings) == _sbe_bucket(
        mongod, pipeline, verbosity, strings
    )


@pytest.mark.backlog_fixed("RM-071")
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize(
    "group_by",
    [
        {"$subtract": ["$b", 1]},
        {"$subtract": [1, "$b"]},
        {"$subtract": ["$a", "$b"]},
        {"$abs": "$b"},
        {"$abs": {"$subtract": ["$a", "$b"]}},
        {"$cond": [{"$gt": ["$b", 3]}, 1, 2]},
        {"$cond": [{"$gt": ["$b", 3]}, "$a", "$b"]},
        {"$cond": {"if": {"$lt": ["$b", 3]}, "then": 1, "else": 2}},
        {"$cond": ["$c", 1, 5]},
        {"$abs": {"$cond": [{"$gt": ["$b", 3]}, 1, 2]}},
        {"$abs": {"$cond": [{"$gt": ["$b", 3]}, "$a", "$b"]}},
        {"$abs": {"$abs": {"$abs": "$b"}}},
        {"$subtract": [{"$abs": "$a"}, {"$abs": "$b"}]},
        {"$subtract": [{"$subtract": ["$a", "$b"]}, 1]},
        {"$add": [{"$abs": "$b"}, 1]},
        {"$multiply": [{"$cond": [{"$gt": ["$b", 3]}, 1, 2]}, "$a"]},
        {"$cond": [{"$gt": [{"$abs": "$b"}, 3]}, 1, 2]},
        {"$cond": [{"$eq": ["$b", 3]}, {"$abs": "$a"}, 7]},
    ],
    ids=[
        "$subtract",
        "1-b",
        "a-b",
        "$abs",
        "abs(a-b)",
        "$cond",
        "cond-fields",
        "cond-object",
        "cond-truthy",
        "abs(cond)",
        "abs(cond-fields)",
        "abs3",
        "abs-abs",
        "sub-sub",
        "abs+1",
        "cond*a",
        "cond-abs-test",
        "cond-abs-result",
    ],
)
def test_explain_of_a_bucket_over_another_expression_in_sbe(
    rust_mongo: Any, mongod: Any, group_by: dict, verbosity: str
) -> None:
    """mongod 8.2.11 compiles each expression class `sbe_stage_builder_
    expression.cpp` has a visitor for under a `$bucket`'s `$switch` and
    explains the aggregate as SBE (`explainVersion` "2"): `$subtract`,
    `$abs` and `$cond` beside `$add` and `$multiply`, each operand that is
    not a slot or a constant bound to a local, checks left off where the
    operand's type decides them, and the locals that survive the optimizer
    numbered from the builder's last frame id. Fixed 2026-12-14."""
    pipeline = [{"$bucket": {"groupBy": group_by, "boundaries": [0, 3, 8], "default": "o"}}]
    # A string in arithmetic is an error on both servers, and an
    # expression runs when the plan does.
    strings = verbosity != "executionStats"
    assert _sbe_bucket(rust_mongo, pipeline, verbosity, strings) == _sbe_bucket(
        mongod, pipeline, verbosity, strings
    )


def _sbe_group_over_index(
    client: Any, pipeline: list[Any], index: list, verbosity: str = "queryPlanner"
) -> Any:
    db = client["rm071i"]
    name = _name()
    db[name].insert_many(
        [{"a": i, "b": i % 7, "c": i % 3, "d": {"e": i % 5}, "s": f"x{i % 4}"} for i in range(30)]
        + [{"a": 1}, {"a": 1, "b": None}, {"a": 3, "b": 2.5}]
    )
    for ix in index:
        db[name].create_index(ix)
    uuid_ = _uuid_text(db, name)
    ex = db.command(
        {
            "explain": {"aggregate": name, "pipeline": pipeline, "cursor": {}},
            "verbosity": verbosity,
        }
    )

    def clean(x: Any) -> Any:
        if isinstance(x, dict):
            skip = {"serverInfo", "serverParameters", "command", "queryShapeHash", "ok"}
            skip |= {"$clusterTime", "operationTime", "optimizationTimeMillis"}
            skip |= {"executionTimeMillis", "executionTimeMillisEstimate"}
            return {k: clean(v) for k, v in x.items() if k not in skip}
        if isinstance(x, list):
            return [clean(v) for v in x]
        return x.replace(uuid_, "<uuid>").replace(name, "<coll>") if isinstance(x, str) else x

    return clean(ex)


def _gt(**match: Any) -> dict:
    return {"$match": match}


_BA = [[("b", 1), ("a", 1)]]
_A = [[("a", 1)]]
_OVER_INDEX = [
    ([_gt(b={"$gt": 1}), {"$group": {"_id": "$a", "n": {"$sum": 1}}}], _BA),
    ([_gt(a={"$gt": 3}), {"$group": {"_id": "$d.e"}}], _A),
    ([_gt(a={"$gt": 3}), {"$group": {"_id": "$$ROOT"}}], _A),
    (
        [
            _gt(a={"$gt": 3}),
            {"$bucket": {"groupBy": "$a", "boundaries": [0, 3, 8, 100], "default": "o"}},
        ],
        _A,
    ),
    ([_gt(b={"$gt": 1}), {"$group": {"_id": "$a", "t": {"$sum": "$a"}}}], _BA),
    ([_gt(b={"$gt": 1}), {"$group": {"_id": "$b", "t": {"$sum": "$a"}}}], _BA),
    ([_gt(b={"$gt": 1}), {"$group": {"_id": "$b", "t": {"$avg": "$a"}}}], _BA),
    ([_gt(b=3), {"$group": {"_id": "$a"}}], _BA),
    (
        [_gt(b={"$gt": 1}), {"$group": {"_id": {"x": "$a", "y": "$c"}}}],
        [[("b", 1), ("a", 1), ("c", 1)]],
    ),
    ([_gt(a={"$gt": 3}), {"$group": {"_id": "$a"}}], _A),
    ([_gt(a={"$gt": 3}), {"$group": {"_id": "$b", "n": {"$sum": "$a"}}}], [[("a", 1), ("b", 1)]]),
    ([{"$group": {"_id": "$a"}}], _A),
    ([_gt(a={"$gt": 3}), {"$group": {"_id": "$b", "all": {"$push": "$$ROOT"}}}], _A),
    ([_gt(a={"$gt": 3}), {"$group": {"_id": "$b", "f": {"$first": "$$ROOT"}}}], _A),
    ([_gt(a={"$gt": 3}), {"$group": {"_id": "$d.e", "t": {"$sum": "$b"}}}], _A),
    ([_gt(a={"$gt": 3}), {"$group": {"_id": "$d.e"}}], [[("a", 1)], [("d.e", 1)]]),
    ([_gt(**{"d.e": {"$gt": 1}}), {"$group": {"_id": "$d.e"}}], [[("d.e", 1)]]),
    (
        [
            _gt(b={"$gt": 3}),
            {"$bucket": {"groupBy": "$a", "boundaries": [0, 3, 8, 100], "default": "o"}},
        ],
        _BA,
    ),
    ([_gt(b={"$gt": 3}), {"$sortByCount": "$a"}], _BA),
    ([_gt(a={"$gt": 3, "$lt": 9}), {"$group": {"_id": "$a", "n": {"$sum": 1}}}], _A),
    ([_gt(a={"$ne": 3}), {"$group": {"_id": "$a"}}], _A),
    # A group with no accumulator is a DISTINCT_SCAN only when the bounds on
    # the index fields before its key are one point each (RM-071).
    ([_gt(b={"$in": [1, 3]}), {"$group": {"_id": "$a"}}], _BA),
    ([_gt(b={"$in": [3]}), {"$group": {"_id": "$a"}}], _BA),
    ([_gt(b={"$gt": 1}), {"$group": {"_id": "$a"}}], [[("b", -1), ("a", -1)]]),
    ([_gt(b={"$gt": 1}), {"$group": {"_id": "$a"}}], _BA),
    ([_gt(b={"$in": [1, 3]}), {"$group": {"_id": "$a"}}], [[("b", -1), ("a", -1)]]),
    ([_gt(b={"$in": [1, 3]}), {"$group": {"_id": "$a", "f": {"$first": "$a"}}}], _BA),
    ([_gt(c=1, b={"$gt": 1}), {"$group": {"_id": "$a"}}], [[("c", 1), ("b", 1), ("a", 1)]]),
    ([_gt(c=1, b=2), {"$group": {"_id": "$a"}}], [[("c", 1), ("b", 1), ("a", 1)]]),
]


@pytest.mark.backlog_fixed("RM-071")
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize(
    "pipeline,index", _OVER_INDEX, ids=[json.dumps(p, default=str)[:70] for p, _ in _OVER_INDEX]
)
def test_explain_of_a_group_over_an_index_in_sbe(
    rust_mongo: Any, mongod: Any, pipeline: list, index: list, verbosity: str
) -> None:
    """mongod runs a group over an index scan in SBE: a `FETCH` under the
    `GROUP` (a dotted key, `$$ROOT`), or, when the index holds every field
    the group reads, the `PROJECTION_COVERED` of its dependency projection
    over the `IXSCAN`, whose `ixseek` reads those key fields (a compound
    index read after a range on its first field, a `$bucket` over its own
    indexed field); a group with no accumulator is read through a
    DISTINCT_SCAN only when the bounds before its key are one point each,
    and over the points of an `$in` or a range on a descending index mongod
    reads the `IXSCAN` and groups it in SBE. Fixed 2026-12-14."""
    assert _sbe_group_over_index(rust_mongo, pipeline, index, verbosity) == _sbe_group_over_index(
        mongod, pipeline, index, verbosity
    )


@pytest.mark.backlog_fixed("RM-071")
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("sort", [{"_id": 1}, {"n": -1}], ids=["by _id", "by n"])
def test_explain_of_a_pushed_root_group_and_sort_counts_the_sort(
    rust_mongo: Any, mongod: Any, sort: dict, verbosity: str
) -> None:
    """A `$group` that `$push`es `$$ROOT` and a `$sort` behind it counts the
    sorted bytes of records read from storage (14,329 for 30 documents),
    not of documents built. Fixed 2026-12-14."""
    pipeline = [
        {"$group": {"_id": "$b", "n": {"$sum": 1}, "all": {"$push": "$$ROOT"}}},
        {"$sort": sort},
    ]
    assert _sbe_bucket(rust_mongo, pipeline, verbosity) == _sbe_bucket(mongod, pipeline, verbosity)


@pytest.mark.backlog_fixed("RM-071")
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$bucket": {"groupBy": "$b", "boundaries": [0, 3, 7], "default": "o"}}, {"$limit": 1}],
        [{"$sortByCount": "$b"}, {"$limit": 1}],
        [{"$sortByCount": "$b"}],
        [
            {"$bucket": {"groupBy": "$b", "boundaries": [0, 3, 7], "default": "o"}},
            {"$bucket": {"groupBy": "$_id", "boundaries": [0, 3, 7], "default": "o"}},
        ],
    ],
    ids=["bucket-limit", "sortbycount-limit", "sortbycount", "bucket-bucket"],
)
def test_explain_of_a_group_and_sort_stage_counts_the_sort(
    rust_mongo: Any, mongod: Any, pipeline: list, verbosity: str
) -> None:
    """The `$sort` a `$sortByCount` or `$bucket` ends with reports the memory
    mongod counts for it (`totalDataSizeSortedBytesEstimate`), with the
    `$limit` behind it folded in, and its `$cursor` hands over every group
    the `$sort` read. Fixed 2026-12-13."""
    assert _sbe_bucket(rust_mongo, pipeline, verbosity) == _sbe_bucket(mongod, pipeline, verbosity)


def _sbe_elem_match(client: Any) -> Any:
    db = client["rm071e"]
    name = _name()
    db[name].insert_many(
        [{"a": i % 3, "r": [i, i + 1]} for i in range(10)] + [{"r": 5}, {"r": [[4]]}, {"r": []}]
    )
    uuid_ = _uuid_text(db, name)
    out = []
    for match in [
        {"r": {"$elemMatch": {"$gt": 3}}},
        {"r": {"$elemMatch": {"$gt": 3, "$lt": 6}}},
        {"r": {"$elemMatch": {"$gt": 3}}, "a": 1},
        {"r": {"$not": {"$elemMatch": {"$gt": 3}}}},
    ]:
        pipeline = [{"$match": match}, {"$count": "n"}]
        ex = db.command("aggregate", name, pipeline=pipeline, explain=True)
        planner = ex.get("queryPlanner") or ex["stages"][0]["$cursor"]["queryPlanner"]
        plan = planner["winningPlan"].get("slotBasedPlan", {}).get("stages", "")
        out.append(
            (
                ex.get("explainVersion"),
                plan.replace(uuid_, "<uuid>"),
                list(db[name].aggregate(pipeline)),
            )
        )
    return out


@pytest.mark.backlog_fixed("RM-071")
def test_explain_of_a_count_behind_an_elem_match_in_sbe(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 runs a `$count` behind the value form of an
    `$elemMatch` over comparisons on one field in SBE: `((isArray(s) &&
    traverseF(s, lambda(l) { ... }, false)) ?: false)`. Fixed 2026-12-07."""
    assert _sbe_elem_match(rust_mongo) == _sbe_elem_match(mongod)


def _sbe_filters(client: Any) -> Any:
    db = client["rm071f"]
    name = _name()
    db[name].insert_many([{"a": i, "b": i % 3} for i in range(10)] + [{"a": None}])
    uuid_ = _uuid_text(db, name)
    out = []
    for pipeline in [
        [{"$match": {"a": {"$in": [None, 1]}}}, {"$count": "n"}],
        [{"$match": {"a": {"$in": [1, 2]}, "c": {"$exists": False}}}, {"$count": "n"}],
        [{"$match": {"a": {"$gt": 1}}}, {"$limit": 2}, {"$group": {"_id": "$b"}}],
    ]:
        ex = db.command("aggregate", name, pipeline=pipeline, explain=True)
        planner = ex.get("queryPlanner") or ex["stages"][0]["$cursor"]["queryPlanner"]
        out.append((ex.get("explainVersion"), str(planner["winningPlan"]).replace(uuid_, "<uuid>")))
    return out


@pytest.mark.backlog_fixed("RM-071")
def test_explain_of_a_filter_sbe_runs_beyond_comparisons(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 runs a `$count` behind an `$in` holding null or an
    `$exists`, and a field-reading `$group` behind a `$limit`, in SBE: an
    `isMember` of the null-folded value, an `exists` program, and the
    dependency projection among the paging. Fixed in slices: comparisons,
    `{a: null}`, an `$in`, a `$ne` and their `$and`s (2026-11-14), an `$in`
    holding null on one field (2026-11-27), an `$exists` on one field and
    the `$limit` (2026-11-28, tests/mongod_live/test_sbe_filtered_front_explain.py)."""
    assert _sbe_filters(rust_mongo) == _sbe_filters(mongod)


def _view_count_explain(client: Any) -> Any:
    db = client["rm072"]
    name = _name()
    db[name].insert_many([{"a": i} for i in range(5)])
    db.command("create", name + "_v", viewOn=name, pipeline=[{"$match": {"a": {"$gt": 1}}}])
    uuid_ = _uuid_text(db, name)
    ex = db.command("explain", {"count": name + "_v"}, verbosity="queryPlanner")
    plan = ex["stages"][0]["$cursor"]["queryPlanner"]["winningPlan"]
    return ex.get("explainVersion"), str(plan).replace(uuid_, "<uuid>"), ex["stages"][1:]


@pytest.mark.backlog_fixed("RM-072")
def test_explain_of_count_on_a_view(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 explains `count` on a view as a slot-based plan: the
    view's `$match` as a `filter` over the scan, the `$count` as a `group`,
    and its `$project` listed after the cursor. Fixed 2026-11-08."""
    assert _view_count_explain(rust_mongo) == _view_count_explain(mongod)


def _view_count_over_an_index(client: Any, query: dict | None) -> Any:
    db = client["rm072i"]
    name = _name()
    db[name].insert_many([{"a": i, "b": i % 3} for i in range(20)])
    db[name].create_index("a")
    db[name].create_index([("b", -1)])
    db.command("create", name + "_v", viewOn=name, pipeline=[{"$match": {"a": {"$gt": 1}}}])
    cmd: dict = {"count": name + "_v"}
    if query is not None:
        cmd["query"] = query
    ex = db.command("explain", cmd, verbosity="queryPlanner")
    plan = ex["stages"][0]["$cursor"]["queryPlanner"]["winningPlan"]
    return ex.get("explainVersion"), plan.get("queryPlan", plan)


@pytest.mark.backlog_fixed("RM-072")
def test_explain_of_count_on_a_view_over_an_index(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 explains `count` on a view whose filter an index serves
    whole as a slot-based plan: a `GROUP` over a `COUNT_SCAN`, since the
    count reads no field. Fixed 2026-11-14 (the `ixseek` of `sbe/stage.rs`;
    tests/mongod_live/test_sbe_count_scan_explain.py)."""
    assert _view_count_over_an_index(rust_mongo, None) == _view_count_over_an_index(mongod, None)


@pytest.mark.backlog_fixed("RM-695")
def test_explain_of_count_on_a_view_fetching_from_an_index(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 explains `count` on a view whose filter is left to a
    `FETCH` over an `IXSCAN` as a slot-based plan too: a `GROUP` over the
    `FETCH` and `IXSCAN`, run as an `nlj` of an `ixseek` and a `seek`.
    Fixed 2026-11-27 (tests/mongod_live/test_sbe_fetch_explain.py)."""
    q = {"b": 2}
    assert _view_count_over_an_index(rust_mongo, q) == _view_count_over_an_index(mongod, q)


@pytest.mark.backlog_fixed("RM-831")
def test_explain_of_count_on_a_view_fetching_from_index_intervals(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 runs the same `FETCH` over an `IXSCAN` of more than one
    point interval (`{b: {$in: [1, 2]}}` over `b_-1`) in SBE too: an
    `unwind` of the seek keys into the `ixseek`. Fixed 2026-11-29
    (tests/mongod_live/test_sbe_fetch_explain.py)."""
    q = {"b": {"$in": [1, 2]}}
    assert _view_count_over_an_index(rust_mongo, q) == _view_count_over_an_index(mongod, q)


def _expr_false_stage(client: Any) -> Any:
    c = client["rm074"][_name()]
    c.insert_one({"a": 1})
    return c.find({"$expr": False}).explain()["queryPlanner"]["winningPlan"].get("stage")


def _explain_leftovers(client: Any) -> list:
    db = client[f"rm074_{_name()}"]
    db.c.insert_many([{"a": [1, 2]}, {"a": 3}])
    db.c.create_index("a")

    def bounds(f: dict) -> Any:
        plan = db.command("explain", {"find": "c", "filter": f})
        stage = plan["queryPlanner"]["winningPlan"]
        return stage.get("inputStage", stage).get("indexBounds")

    filters = [
        {"a": {"$lt": [5]}},
        {"a": {"$gt": [5, 1]}},
        {"a": {"$gte": []}},
        {"a": {"$lt": []}},
        {"a": {"$lte": [[1]]}},
    ]
    return [mongo_answer(lambda f=f: bounds(f)) for f in filters]


def _no_scripting(client: Any) -> list:
    db = client["rm074s"]
    db.drop_collection("c")
    db.c.insert_one({"a": 3})
    mr = {
        "mapReduce": "c",
        "map": "function(){emit(1,1)}",
        "reduce": "function(k,v){return 1}",
        "out": {"inline": 1},
    }
    return [
        mongo_answer(lambda: list(db.c.find({"$where": "this.a == 3"}))),
        mongo_answer(lambda: db.command("explain", mr)),
    ]


@pytest.mark.backlog_fixed("RM-074")
def test_explain_leftovers(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 bounds a comparison to an array: `[MinKey, [ 5 ]]` for
    `$lt`, `[5, MaxKey]` (the first element) for `$gt`."""
    assert _explain_leftovers(rust_mongo) == _explain_leftovers(mongod)


@pytest.mark.backlog_fixed("RM-074")
def test_where_and_map_reduce_explain_without_javascript(rust_mongo: Any) -> None:
    """`$where` in `find` and `explain` of `mapReduce` are refused as a
    `--noscripting` mongod 8.2.11 refuses them (measured 2026-10-20; no
    JavaScript engine is built, scope decision, Joe 2026-10-16)."""
    assert _no_scripting(rust_mongo) == [
        ("err", 6108304, "no globalScriptEngine in $where parsing"),
        (
            "err",
            31264,
            "Executor error during MapReduce command on namespace: rm074s.c :: caused by :: "
            "Cannot run server-side javascript without the javascript engine enabled",
        ),
    ]


@pytest.mark.backlog_fixed("RM-074")
def test_explain_of_expr_false_is_eof(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 folds `{$expr: false}` and explains it as `EOF`."""
    assert _expr_false_stage(rust_mongo) == _expr_false_stage(mongod) == "EOF"


_EXPR_FILTERS = [
    {"$expr": True},
    {"$expr": 0},
    {"$expr": {"$and": [True, {"$eq": ["$a", 1]}]}},
    {"$expr": {"$or": [False, {"$eq": ["$a", 1]}]}},
    {"$expr": {"$eq": ["$a", 1]}},
    {"$expr": {"$gt": [1, "$a"]}},
    {"$expr": {"$gte": ["$a", None]}},
    {"$expr": {"$lte": ["$a", {"$add": [1, 1]}]}},
    {"$expr": {"$eq": ["$$CURRENT.a", 1]}},
    {"$expr": {"$and": [{"$eq": ["$a", 1]}, {"$lt": ["$b", 4]}]}},
    {"$expr": {"$or": [{"$eq": ["$a", 1]}, {"$eq": ["$a", 2]}]}},
    {"$expr": {"$in": ["$a", [1, 2]]}},
    {"$expr": {"$in": ["$a", [1, None]]}},
    {"$expr": {"$in": ["$a", []]}},
    {"$expr": {"$eq": ["$a", [1]]}},
    {"$expr": {"$eq": ["$a", "$b"]}},
    {"$expr": {"$abs": "$b"}},
    {"b": 2, "$expr": {"$eq": ["$a", 2]}},
    {"b": 2, "$and": [{"$expr": {"$eq": ["$a", 2]}}, {"$expr": "$q"}]},
]


def _expr_plans(client: Any) -> list:
    """`parsedQuery`, the winning plan's stages and filters, and the order of
    `find`, for each filter, over three collections: no index, an index on
    `a`, and a multikey index on `a`."""
    db = client[f"rm074_{_name()}"]
    docs = [{"_id": i, "a": i % 3, "b": i} for i in range(6)]
    db.plain.insert_many(docs)
    db.indexed.insert_many(docs)
    db.indexed.create_index("a")
    db.multikey.insert_many(docs + [{"_id": 9, "a": [1, 2]}])
    db.multikey.create_index("a")

    def shape(node: dict) -> dict:
        out = {k: node[k] for k in ("stage", "filter", "indexBounds") if k in node}
        if "inputStage" in node:
            out["inputStage"] = shape(node["inputStage"])
        return out

    out = []
    for coll in (db.plain, db.indexed, db.multikey):
        for f in _EXPR_FILTERS:
            plan = coll.find(f).explain()["queryPlanner"]
            order = [d["_id"] for d in coll.find(f)]
            out.append((coll.name, f, plan["parsedQuery"], shape(plan["winningPlan"]), order))
    return out


@pytest.mark.backlog_fixed("RM-074")
def test_expr_is_optimised_and_rewritten_for_the_planner(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 optimises `$expr` (a constant folds to `$alwaysFalse` or
    drops out, constants print as `$const`) and derives index-usable twins
    from it (`{a: {$_internalExprEq: 1}}`), which choose the plan and so the
    order `find` returns. The Rust server explained `$expr` as written and
    always scanned the collection."""
    for got, want in zip(_expr_plans(rust_mongo), _expr_plans(mongod), strict=True):
        assert got == want


# --------------------------------------------------- 7.074 change streams --


def _bad_token(client: Any, data: str) -> tuple:
    c = client["rm075"][_name()]
    c.insert_one({"a": 1})

    def run() -> Any:
        with c.watch(resume_after={"_data": data}, max_await_time_ms=100) as s:
            return s.try_next()

    return code_of(mongo_answer(run))


@pytest.mark.backlog_fixed("RM-075")
def test_undecodable_resume_token_errors(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 parses `_data` as a KeyString and reports where it
    failed (15, 50811) rather than one error for every bad token."""
    for data in ("82", "00", "8200000000"):
        assert _bad_token(rust_mongo, data) == _bad_token(mongod_rs, data), data


def _well_formed_foreign_token(client: Any) -> tuple:
    """Resume a collection stream from a token in mongod's own format that
    decodes cleanly (a v2 event token from another deployment)."""
    c = client["rm075"][_name()]
    c.insert_one({"a": 1})
    data = "8200000000000000012B042C0100296E5A1004000102030405060708090A0B0C0D0E0F4600"

    def run() -> Any:
        with c.watch(resume_after={"_data": data}, max_await_time_ms=100) as s:
            return s.try_next()

    return code_of(mongo_answer(run))


@pytest.mark.backlog_fixed("RM-075")
def test_well_formed_mongod_token_is_looked_up(rust_mongo: Any, mongod_rs: Any) -> None:
    """A token in mongod's format that decodes: mongod 8.2.11 looks for it
    in its oplog from the token's time and answers 280 (`the resume token was
    not found`) at the first event it finds instead."""
    expected = _well_formed_foreign_token(mongod_rs)
    assert expected == ("err", 280)
    assert _well_formed_foreign_token(rust_mongo) == expected


def _type_bits_token(client: Any, bits: Any) -> tuple:
    c = client["rm075"][_name()]
    c.insert_one({"a": 1})
    data = "8200000000000000012B042C0100296E5A1004000102030405060708090A0B0C0D0E0F4600"

    def run() -> Any:
        with c.watch(resume_after={"_data": data, "_typeBits": bits}, max_await_time_ms=100) as s:
            return s.try_next()

    return code_of(mongo_answer(run))


@pytest.mark.backlog_fixed("RM-075")
def test_type_bits_of_wrong_type_or_all_zero(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 refuses a `_typeBits` that is not BinData (40648), and
    reads a token whose type bits are all zero as it reads one without."""
    for bits in ("x", Binary(b"\x00", 0), Binary(b"", 0)):
        assert _type_bits_token(rust_mongo, bits) == _type_bits_token(mongod_rs, bits), bits


@pytest.mark.backlog_fixed("RM-075")
def test_type_bits_that_change_a_number(rust_mongo: Any, mongod_rs: Any) -> None:
    """Type bits `0x01` make the token's version a double: mongod 8.2.11
    answers 50854 (`wrong type for version`)."""
    expected = _type_bits_token(mongod_rs, Binary(b"\x01", 0))
    assert expected == ("err", 50854)
    assert _type_bits_token(rust_mongo, Binary(b"\x01", 0)) == expected


@pytest.mark.backlog_fixed("RM-075")
def test_a_decimal_from_a_double_in_a_token(rust_mongo: Any, mongod_rs: Any) -> None:
    """A small-magnitude number whose type bits said decimal: mongod 8.2.11
    rebuilt the decimal from the double and its continuation, and rescaling
    its exponent failed with 50830, where this server answered 40647."""

    def answer(client: Any) -> Any:
        c = client["rm075d"][_name()]
        c.insert_one({"a": 1})
        token = {
            "_data": "8200000000000000012A5FFE0000000000056BC75E2D6310000004",
            "_typeBits": Binary(b"\x03", 0),
        }

        def run() -> Any:
            with c.watch(resume_after=token, max_await_time_ms=100) as s:
                return s.try_next()

        return code_of(mongo_answer(run))

    expected = answer(mongod_rs)
    assert expected == ("err", 50830)
    assert answer(rust_mongo) == expected


def _change_stream_explain_ns(client: Any) -> Any:
    db = client["rm076"]
    name = _name()
    db[name].insert_one({"a": 1})
    ex = db.command("aggregate", name, pipeline=[{"$changeStream": {}}], explain=True)
    stages = ex.get("stages") or []
    first = stages[0].get("$cursor", {}) if stages else ex
    return first.get("queryPlanner", {}).get("namespace")


@pytest.mark.backlog_fixed("RM-076")
def test_explain_of_a_change_stream_scans_the_oplog(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 explained a `$changeStream` as a scan of `local.oplog.rs`,
    and this server explained its own plan over the collection; it now
    explains mongod's read (`tests/mongod_live/test_change_stream_explain.py`
    compares the whole reply)."""
    expected = _change_stream_explain_ns(mongod_rs)
    assert expected == "local.oplog.rs"
    assert _change_stream_explain_ns(rust_mongo) == expected


def _delete_order(client: Any) -> list:
    c = client["rm077"][_name()]
    c.insert_many([{"_id": 1, "a": 1}, {"_id": 2, "a": 1}])
    with c.watch() as s:
        c.update_many({}, {"$set": {"b": 1}})
        c.delete_many({})
        out = []
        deadline = time.monotonic() + 10
        while len(out) < 4 and time.monotonic() < deadline:
            ev = s.try_next()
            if ev is not None:
                out.append((ev["operationType"], ev["documentKey"]["_id"]))
    return out


@pytest.mark.backlog_fixed("RM-077")
def test_delete_order_after_a_multi_update(rust_mongo: Any, mongod_rs: Any) -> None:
    """The order a `delete` with `limit: 0` deletes in after a `multi`
    update, as seen in the change stream (mongod 8.2.11 reversed it)."""
    assert _delete_order(rust_mongo) == _delete_order(mongod_rs)


def _start_after_drop_database(client: Any) -> Any:
    db = client["rm078_" + uuid.uuid4().hex[:6]]
    token = None
    with db.watch() as s:
        db["c"].insert_one({"a": 1})
        client.drop_database(db.name)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            ev = s.try_next()
            if ev is not None and ev["operationType"] == "dropDatabase":
                token = ev["_id"]
                break
    assert token is not None, "no dropDatabase event"

    def run() -> Any:
        with db.watch(start_after=token) as s2:
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                ev = s2.try_next()
                if ev is not None:
                    return ev["operationType"]
            return None

    return mongo_answer(run)


@pytest.mark.backlog_fixed("RM-078")
def test_start_after_a_drop_database_token(rust_mongo: Any, mongod_rs: Any) -> None:
    """At database scope, `startAfter` the token of a `dropDatabase` event:
    mongod 8.2.11 delivers the `invalidate` again."""
    expected = _start_after_drop_database(mongod_rs)
    assert expected == ("ok", "invalidate")
    assert _start_after_drop_database(rust_mongo) == expected


def _not_found_message(client: Any) -> tuple:
    c = client["rm078"][_name()]
    tokens = {}
    with c.watch() as s:
        c.insert_one({"_id": "k" * 300})
        c.insert_one({"_id": "other"})
        deadline = time.monotonic() + 10
        while len(tokens) < 2 and time.monotonic() < deadline:
            ev = s.try_next()
            if ev is not None:
                tokens[ev["documentKey"]["_id"]] = ev["_id"]["_data"]
    assert len(tokens) == 2, "no insert events"

    def run() -> Any:
        with c.watch(
            [{"$match": {"documentKey._id": "other"}}], resume_after={"_data": tokens["k" * 300]}
        ) as s2:
            return s2.try_next()

    ans = mongo_answer(run)
    if ans[0] != "err":
        return ans
    printed = re.findall(r'_data: "([^"]*)"', ans[2])
    return (ans[1], "the resume token was not found" in ans[2], printed == [tokens["other"]])


@pytest.mark.backlog_fixed("RM-078")
def test_resume_token_not_found_message_names_the_event_found(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's 280 `cannot resume stream; the resume token was not
    found. {_data: ...}` names the token of the event the stream found in
    the resumed one's place (here the `other` insert its `$match` lets
    through), not the token it was asked to resume from."""
    expected = _not_found_message(mongod_rs)
    assert expected == (280, True, True)
    assert _not_found_message(rust_mongo) == expected


@contextlib.contextmanager
def auth_rust(tmp_path: Any) -> Iterator[tuple]:
    """A fresh `secantusd-mdb --auth` with `root`, `alice@admin` and
    `bob@p5b` (password `pw`); yields `(host, port)`."""
    proc = subprocess.Popen(
        [str(RS_BINARY), "--auth", "--port", "0", "--storage-path", str(tmp_path / "auth")],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    watch_server(proc, str(tmp_path / "auth"))
    try:
        assert proc.stdout is not None
        m = _RS_BANNER.search(proc.stdout.readline())
        assert m, "secantusd-mdb did not start"
        drain_output(proc)
        host, port = m.group(1), int(m.group(2))
        local = pymongo.MongoClient(host=host, port=port, directConnection=True)
        local.admin.command("createUser", "root", pwd="pw", roles=["root"])
        root = pymongo.MongoClient(
            host=host, port=port, directConnection=True, username="root", password="pw"
        )
        root.admin.command("createUser", "alice", pwd="pw", roles=["readWriteAnyDatabase"])
        root.p5b.command("createUser", "bob", pwd="pw", roles=[{"role": "readWrite", "db": "p5b"}])
        yield host, port
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(tmp_path / "auth", ignore_errors=True)


def _login(host: str, port: int, user: str, db: str) -> Any:
    return pymongo.MongoClient(
        host=host, port=port, directConnection=True, username=user, password="pw", authSource=db
    )


def _txn_event_uid(tmp_path: Any) -> bytes:
    """The `lsid.uid` on a transaction's change event, run by `bob@p5b`."""
    with auth_rust(tmp_path) as (host, port):
        bob = _login(host, port, "bob", "p5b")
        c = bob.p5b[_name()]
        with c.watch() as s:
            with bob.start_session() as sess, sess.start_transaction():
                c.insert_one({"_id": 1}, session=sess)
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                ev = s.try_next()
                if ev is not None:
                    return bytes(ev["lsid"]["uid"])
        raise AssertionError("no change event")


@pytest.mark.backlog_fixed("RM-078")
def test_transaction_event_uid_hashes_the_user(tmp_path: Any) -> None:
    """mongod 8.2.11 (an auth-enabled replica set, measured 2026-10-16)
    stamps a transaction's change events with `lsid.uid` the SHA-256 of
    `user@db`: `bob@p5b` here, `alice@admin` for an admin user."""
    import hashlib

    assert _txn_event_uid(tmp_path) == hashlib.sha256(b"bob@p5b").digest()


def _local_session_uids(tmp_path: Any) -> list:
    """`$listLocalSessions: {}` as `alice@admin`, after `bob@p5b` has used a
    session of his own: whose sessions it lists, by `uid`."""
    import hashlib

    names = {
        hashlib.sha256(b"alice@admin").digest(): "alice",
        hashlib.sha256(b"bob@p5b").digest(): "bob",
        hashlib.sha256(b"root@admin").digest(): "root",
        hashlib.sha256(b"").digest(): "nobody",
    }
    with auth_rust(tmp_path) as (host, port):
        bob = _login(host, port, "bob", "p5b")
        with bob.start_session() as s:
            bob.p5b.x.find_one({}, session=s)
        alice = _login(host, port, "alice", "admin")
        with alice.start_session() as s:
            alice.p5b.x.find_one({}, session=s)
            rows = list(alice.admin.aggregate([{"$listLocalSessions": {}}], session=s))
        return sorted({names.get(bytes(r["_id"]["uid"]), "?") for r in rows})


@pytest.mark.backlog_fixed("RM-156")
def test_list_local_sessions_lists_the_callers_by_user_hash(tmp_path: Any) -> None:
    """mongod 8.2.11 (an auth-enabled replica set, measured 2026-10-16):
    `$listLocalSessions: {}` lists only the calling user's sessions, each
    `_id.uid` the SHA-256 of `user@db`."""
    assert _local_session_uids(tmp_path) == ["alice"]


def _pre_image_in_txn(client: Any) -> Any:
    db = client["rm079"]
    name = _name()
    db.create_collection(name, changeStreamPreAndPostImages={"enabled": True})
    c = db[name]
    c.insert_one({"_id": 1, "a": 1})
    with c.watch(full_document_before_change="required") as s:
        with client.start_session() as sess, sess.start_transaction():
            c.update_one({"_id": 1}, {"$set": {"a": 2}}, session=sess)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            ev = s.try_next()
            if ev is not None:
                return (ev["operationType"], ev.get("fullDocumentBeforeChange"))
    return None


@pytest.mark.backlog_fixed("RM-079")
def test_pre_image_of_an_update_in_a_transaction(rust_mongo: Any, mongod_rs: Any) -> None:
    """`fullDocumentBeforeChange: "required"` on an update made in a
    transaction (not probed before): mongod 8.2.11 delivers the pre-image."""
    expected = _pre_image_in_txn(mongod_rs)
    assert expected == ("update", {"_id": 1, "a": 1})
    assert _pre_image_in_txn(rust_mongo) == expected


def _stream_option(client: Any, option: dict) -> Any:
    db = client["rm079"]
    name = _name()
    c = db[name]
    c.insert_one({"_id": 1, "a": 1})
    reply = mongo_answer(
        lambda: db.command(
            "aggregate", name, pipeline=[{"$changeStream": option}], cursor={"batchSize": 0}
        )
    )
    if reply[0] == "err":
        return code_of(reply)
    cid = reply[1]["cursor"]["id"]
    c.update_one({"_id": 1}, {"$set": {"a": 2}})
    db.create_collection(name + "_b")
    events: list = []
    deadline = time.monotonic() + 5
    while len(events) < 2 and time.monotonic() < deadline:
        more = db.command("getMore", cid, collection=name, maxTimeMS=200)
        events += more["cursor"]["nextBatch"]
    db.command("killCursors", name, cursors=[cid])
    return [(e["operationType"], e.get("fullDocument")) for e in events]


@pytest.mark.backlog_fixed("RM-079")
@pytest.mark.parametrize(
    "option",
    [
        {"fullDocument": "updateLookup", "matchCollectionUUIDForUpdateLookup": True},
        {"showSystemEvents": True},
    ],
    ids=["matchCollectionUUIDForUpdateLookup", "showSystemEvents"],
)
def test_change_stream_options_not_probed(rust_mongo: Any, mongod_rs: Any, option: dict) -> None:
    """Two `$changeStream` options the 2026-10-11 probe left out: whether
    mongod 8.2.11 accepts them, and the events an update delivers."""
    assert _stream_option(rust_mongo, option) == _stream_option(mongod_rs, option)


def _expanded_txn_events(client: Any) -> list:
    c = client["rm079"][_name()]
    c.insert_one({"_id": 0})
    out: list = []
    with c.watch(show_expanded_events=True) as s:
        with client.start_session() as sess, sess.start_transaction():
            c.insert_one({"_id": 1}, session=sess)
            c.insert_one({"_id": 2}, session=sess)
        c.insert_one({"_id": 3})
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            ev = s.try_next()
            if ev is not None:
                out.append(ev["operationType"])
                if ev.get("documentKey", {}).get("_id") == 3:
                    break
    return out


@pytest.mark.backlog_fixed("RM-079")
def test_end_of_transaction_with_expanded_events(rust_mongo: Any, mongod_rs: Any) -> None:
    """The events of a two-insert transaction under `showExpandedEvents`
    (`endOfTransaction` was not measured): as mongod 8.2.11 delivers them."""
    assert _expanded_txn_events(rust_mongo) == _expanded_txn_events(mongod_rs)


def _split_events(client: Any) -> list:
    c = client["rm079"][_name()]
    c.insert_one({"_id": 1, "a": "x" * (7 << 20)})
    pipeline = [{"$changeStreamSplitLargeEvent": {}}]
    out: list = []
    with c.watch(pipeline, full_document="updateLookup") as s:
        c.update_one({"_id": 1}, {"$set": {"b": "y" * (7 << 20)}})
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            ev = s.try_next()
            if ev is not None:
                split = ev.get("splitEvent")
                out.append((split, sorted(k for k in ev if k != "splitEvent")))
                if split is None or split["fragment"] == split["of"]:
                    break
    return out


def _resume_from_a_fragment(client: Any) -> list:
    c = client["rm079"][_name()]
    c.insert_one({"_id": 1, "a": "x" * (7 << 20)})
    pipeline = [{"$changeStreamSplitLargeEvent": {}}]
    first = None
    with c.watch(pipeline, full_document="updateLookup") as s:
        c.update_one({"_id": 1}, {"$set": {"b": "y" * (7 << 20)}})
        c.insert_one({"_id": 2})
        deadline = time.monotonic() + 20
        while first is None and time.monotonic() < deadline:
            first = s.try_next()
    assert first is not None and first.get("splitEvent", {}).get("fragment") == 1
    out: list = []
    with c.watch(pipeline, full_document="updateLookup", resume_after=first["_id"]) as s:
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            ev = s.try_next()
            if ev is not None:
                out.append((ev.get("splitEvent"), sorted(k for k in ev if k != "splitEvent")))
                if ev.get("documentKey", {}).get("_id") == 2:
                    break
    return out


@pytest.mark.backlog_fixed("RM-079")
def test_resume_from_a_fragment(rust_mongo: Any, mongod_rs: Any) -> None:
    """Resuming from the first fragment's token gives the fragments after
    it, then the next event, as mongod 8.2.11 does."""
    expected = _resume_from_a_fragment(mongod_rs)
    assert len(expected) > 1
    assert _resume_from_a_fragment(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-079")
def test_an_event_over_16mb_is_split(rust_mongo: Any, mongod_rs: Any) -> None:
    """An update event over the BSON limit (a 7 MB document, a 7 MB `$set`,
    `fullDocument: updateLookup`) under `$changeStreamSplitLargeEvent`: the
    fragments and the fields each carries, as mongod 8.2.11 splits it."""
    expected = _split_events(mongod_rs)
    assert len(expected) > 1
    assert _split_events(rust_mongo) == expected


# -------------------------------------------------------- 7.073 cursors --


def _cursor_sees_writes(client: Any) -> list:
    c = client["rm080"][_name()]
    c.insert_many([{"_id": i} for i in range(1, 5)])
    cur = c.find().batch_size(1)
    first = next(cur)["_id"]
    c.delete_one({"_id": 4})
    c.insert_one({"_id": 5})
    return [first] + [d["_id"] for d in cur]


@pytest.mark.backlog_fixed("RM-080")
def test_get_more_sees_writes_made_since_the_find(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reads on as the cursor is read: a document deleted
    after the first batch does not appear, one inserted does."""
    assert _cursor_sees_writes(rust_mongo) == _cursor_sees_writes(mongod)


def _index_scan_sees_writes(client: Any) -> list:
    c = client["rm080"][_name()]
    c.insert_many([{"_id": i, "x": i} for i in range(1, 7)])
    c.create_index("x")
    cur = c.find({"x": {"$gte": 0}}).batch_size(2)
    first = [next(cur)["_id"], next(cur)["_id"]]
    c.delete_one({"_id": 4})
    c.update_one({"_id": 1}, {"$set": {"x": 10}})
    c.insert_one({"_id": 7, "x": 3.5})
    return first + [d["_id"] for d in cur]


@pytest.mark.backlog_fixed("RM-080")
def test_index_scan_get_more_sees_writes_made_since_the_find(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 resumes an index scan after its (key, RecordId): a
    document deleted ahead does not appear, one inserted ahead does, and
    one whose key moved ahead of the position comes back a second time."""
    got, want = _index_scan_sees_writes(rust_mongo), _index_scan_sees_writes(mongod)
    assert want == [1, 2, 3, 7, 5, 6, 1]
    assert got == want


def _aggregate_sees_writes(client: Any) -> list:
    c = client["rm080"][_name()]
    c.insert_many([{"_id": i} for i in range(1, 5)])
    cur = c.aggregate([{"$match": {"_id": {"$gte": 0}}}], batchSize=1)
    first = next(cur)["_id"]
    c.delete_one({"_id": 4})
    c.insert_one({"_id": 5})
    return [first] + [d["_id"] for d in cur]


@pytest.mark.backlog_fixed("RM-080")
def test_aggregate_get_more_sees_writes_made_since_the_command(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 streams a `$match` pipeline as it streams a `find`."""
    assert _aggregate_sees_writes(rust_mongo) == _aggregate_sees_writes(mongod)


# Pipelines by how mongod reads them: whole in the query, its stages pushed
# into SBE with the read, or through its cursor stage's buffer.
_STREAMED_PIPELINES = {
    "project": [{"$project": {"x": 1}}],
    "project_match": [{"$project": {"x": 1}}, {"$match": {"x": {"$gte": 0}}}],
    "limit": [{"$limit": 1000}],
    "sort_id": [{"$sort": {"_id": 1}}],
    "lookup": [{"$lookup": {"from": "none", "localField": "x", "foreignField": "x", "as": "j"}}],
    "addFields": [{"$addFields": {"y": {"$add": ["$x", 1]}}}],
    "unwind": [{"$unwind": "$a"}],
    "redact": [{"$redact": "$$KEEP"}],
    "addFields_match": [{"$addFields": {"y": "$x"}}, {"$match": {"y": {"$gte": 0}}}],
    "sort_unindexed": [{"$sort": {"x": 1}}],
}


def _pipelines_see_writes(client: Any) -> dict:
    """Which writes made after the first document each pipeline's cursor
    returns: deleting `_id` 3 and 199, changing `_id` 2, inserting 201."""
    out = {}
    for name, pipeline in _STREAMED_PIPELINES.items():
        c = client["rm080"][_name()]
        c.insert_many([{"_id": i, "x": i, "a": [i, -i]} for i in range(1, 201)])
        cur = c.aggregate(pipeline, batchSize=1)
        docs = [next(cur)]
        c.delete_one({"_id": 3})
        c.delete_one({"_id": 199})
        c.update_one({"_id": 2}, {"$set": {"x": 1000}})
        c.insert_one({"_id": 201, "x": 201, "a": [0]})
        docs += list(cur)
        ids = [d["_id"] for d in docs]
        out[name] = [
            3 not in ids,
            199 not in ids,
            any(d["_id"] == 2 and d.get("x") == 1000 for d in docs),
            201 in ids,
        ]
    return out


@pytest.mark.backlog_fixed("RM-080")
def test_aggregate_pipelines_read_on_as_mongod_reads_them(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reads a pipeline its planner takes whole, or one whose
    `$lookup` it pushes into SBE, batch by batch: every write shows. Other
    stages read through a buffer filled ahead of them, so only writes past
    it show; an unindexed `$sort` reads everything first."""
    got, want = _pipelines_see_writes(rust_mongo), _pipelines_see_writes(mongod)
    assert want["project_match"] == [True, True, True, True]
    assert want["addFields"] == [False, True, False, True]
    assert want["sort_unindexed"] == [False, False, False, False]
    assert got == want


def _buffered(client: Any, n: int, batch: int, more: int = 0, pad: int = 0) -> int:
    """How many documents an `$addFields` pipeline returns from a collection
    of `n` emptied after its first batch (and a `getMore` of `more`): what its
    cursor stage had read by then."""
    db = client["rm080"]
    c = db[_name()]
    c.insert_many([{"_id": i, "p": "x" * pad} for i in range(1, n + 1)])
    reply = db.command(
        "aggregate", c.name, pipeline=[{"$addFields": {"y": 1}}], cursor={"batchSize": batch}
    )
    got = len(reply["cursor"]["firstBatch"])
    cursor = reply["cursor"]["id"]
    if more:
        reply = db.command("getMore", cursor, collection=c.name, batchSize=more)
        got += len(reply["cursor"]["nextBatch"])
        cursor = reply["cursor"]["id"]
    c.delete_many({})
    while cursor:
        reply = db.command("getMore", cursor, collection=c.name)
        got += len(reply["cursor"]["nextBatch"])
        cursor = reply["cursor"]["id"]
    return got


def _buffers(client: Any) -> list:
    return [
        _buffered(client, 300, 1),
        _buffered(client, 300, 0),
        _buffered(client, 1000, 101),
        _buffered(client, 300, 1, more=40),
        _buffered(client, 40, 1, pad=200_000),
    ]


@pytest.mark.backlog_fixed("RM-080")
def test_aggregate_cursor_stage_buffers_as_mongod_does(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's cursor stage reads 32 documents, then twice as many at
    each refill (32 + 64 + 128 for a first batch of 101), stopping at the
    document that brings a buffer to 4 MB; `batchSize: 0` reads none."""
    got, want = _buffers(rust_mongo), _buffers(mongod)
    assert want == [32, 0, 224, 96, 21]
    assert got == want


def _aggregate_error_batch(client: Any) -> tuple:
    """Where an error in the second document of a buffered pipeline lands."""
    db = client["rm080"]
    c = db[_name()]
    c.insert_many([{"_id": i, "s": "bad" if i == 2 else str(i)} for i in range(1, 50)])
    reply = db.command(
        "aggregate",
        c.name,
        pipeline=[{"$addFields": {"n": {"$toInt": "$s"}}}],
        cursor={"batchSize": 1},
    )
    first = [d["_id"] for d in reply["cursor"]["firstBatch"]]
    more = mongo_answer(
        lambda: db.command("getMore", reply["cursor"]["id"], collection=c.name, batchSize=2)
    )
    return first, code_of(more)


@pytest.mark.backlog_fixed("RM-080")
def test_aggregate_stages_run_as_the_cursor_is_read(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 runs a buffered document through the stages only when
    the cursor reaches it: the error in the second is the `getMore`'s."""
    got, want = _aggregate_error_batch(rust_mongo), _aggregate_error_batch(mongod)
    assert want == ([1], ("err", 241))
    assert got == want


def _unstreamed_see_writes(client: Any) -> dict:
    """The pipelines mongod reads on that this server does not yet: a
    `$group` on `_id` (no group at all to mongod), a `$unionWith`, and any
    pipeline asked for a first batch of none."""
    out = {}
    for name, pipeline, batch in (
        ("group_id", [{"$group": {"_id": "$_id"}}], 1),
        ("union_with", [{"$unionWith": "none"}], 1),
        ("group_x_batch_0", [{"$group": {"_id": "$x"}}], 0),
    ):
        db = client["rm080"]
        c = db[_name()]
        c.insert_many([{"_id": i, "x": i} for i in range(1, 201)])
        reply = db.command("aggregate", c.name, pipeline=pipeline, cursor={"batchSize": batch})
        got = len(reply["cursor"]["firstBatch"])
        cursor = reply["cursor"]["id"]
        c.delete_many({})
        while cursor:
            reply = db.command("getMore", cursor, collection=c.name)
            got += len(reply["cursor"]["nextBatch"])
            cursor = reply["cursor"]["id"]
        out[name] = got
    return out


@pytest.mark.backlog_fixed("RM-080")
def test_aggregate_group_on_id_union_with_and_empty_first_batch_read_on(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 buffers a `$group` on `_id` and a `$unionWith`'s first
    collection as it buffers any streaming stage, and runs nothing for a
    first batch of none: emptied after the command, each returns what it
    had read by then."""
    got, want = _unstreamed_see_writes(rust_mongo), _unstreamed_see_writes(mongod)
    assert want == {"group_id": 32, "union_with": 32, "group_x_batch_0": 0}
    assert got == want


def _id_sorted_sees_writes(client: Any) -> list:
    c = client["rm080"][_name()]
    c.insert_many([{"_id": i} for i in range(1, 5)])
    cur = c.find().sort("_id", 1).batch_size(1)
    first = next(cur)["_id"]
    c.insert_one({"_id": 5})
    return [first] + [d["_id"] for d in cur]


@pytest.mark.backlog_fixed("RM-080")
def test_id_sorted_get_more_sees_writes_made_since_the_find(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 walks the `_id` index for an `_id` sort, so a document
    inserted after the first batch is returned."""
    assert _id_sorted_sees_writes(rust_mongo) == _id_sorted_sees_writes(mongod)


def _backward_index_scan_sees_writes(client: Any, descending: bool = False) -> list:
    """A scan down an ascending index (or forward along a descending one)
    read two at a time, with writes between the batches."""
    c = client["rm080"][_name()]
    c.insert_many([{"_id": i, "x": i} for i in range(1, 7)])
    if descending:
        c.create_index([("x", -1)])
        cur = c.find({"x": {"$gte": 0}}).batch_size(2)
    else:
        c.create_index("x")
        cur = c.find({"x": {"$gte": 0}}).sort("x", -1).batch_size(2)
    first = [next(cur)["_id"], next(cur)["_id"]]
    c.delete_one({"_id": 4})
    c.update_one({"_id": 6}, {"$set": {"x": 0.5}})
    c.insert_one({"_id": 7, "x": 3.5})
    return first + [d["_id"] for d in cur]


@pytest.mark.backlog_fixed("RM-080")
def test_backward_index_scan_get_more_sees_writes_made_since_the_find(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 resumes a backward index scan before its (key,
    RecordId): a document deleted ahead does not appear, one inserted ahead
    does, and one whose key moved ahead comes back a second time."""
    got, want = (
        _backward_index_scan_sees_writes(rust_mongo),
        _backward_index_scan_sees_writes(mongod),
    )
    assert want == [6, 5, 7, 3, 2, 1, 6]
    assert got == want


@pytest.mark.backlog_fixed("RM-080")
def test_descending_index_get_more_sees_writes_made_since_the_find(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 reads a descending index as it reads any other: on
    from the position, seeing writes made since the last batch."""
    got = _backward_index_scan_sees_writes(rust_mongo, descending=True)
    want = _backward_index_scan_sees_writes(mongod, descending=True)
    assert want == [6, 5, 7, 3, 2, 1, 6]
    assert got == want


def _id_scans_see_writes(client: Any) -> list:
    out = []
    for read in (
        lambda c: c.find({"_id": {"$gte": 2}}).batch_size(1),
        lambda c: c.find().sort("_id", -1).batch_size(1),
    ):
        c = client["rm080"][_name()]
        c.insert_many([{"_id": i} for i in range(1, 5)])
        cur = read(c)
        first = next(cur)["_id"]
        c.delete_one({"_id": 3})
        c.insert_many([{"_id": 0}, {"_id": 5}])
        out.append([first] + [d["_id"] for d in cur])
    return out


@pytest.mark.backlog_fixed("RM-080")
def test_id_index_get_more_sees_writes_made_since_the_find(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 walks the `_id` index either way, resuming after its
    key: of two documents inserted after the first batch, the one ahead of
    the position is returned and the one behind it is not."""
    got, want = _id_scans_see_writes(rust_mongo), _id_scans_see_writes(mongod)
    assert want == [[2, 4, 5], [4, 2, 1, 0]]
    assert got == want


def _natural_backward_sees_writes(client: Any) -> list:
    c = client["rm080"][_name()]
    c.insert_many([{"_id": i} for i in range(1, 7)])
    cur = c.find().sort("$natural", -1).batch_size(2)
    first = [next(cur)["_id"], next(cur)["_id"]]
    c.delete_one({"_id": 3})
    c.insert_one({"_id": 7})
    return first + [d["_id"] for d in cur]


@pytest.mark.backlog_fixed("RM-080")
def test_natural_backward_get_more_sees_writes_made_since_the_find(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 reads `$natural: -1` back from the position: a document
    deleted ahead does not appear, and one inserted since lands behind it."""
    got, want = _natural_backward_sees_writes(rust_mongo), _natural_backward_sees_writes(mongod)
    assert want == [6, 5, 4, 2, 1]
    assert got == want


def _foreign_ids_in_order(client: Any) -> list:
    """An `_id` sort over `_id`s whose keys keep an older encoding: read as
    before, in mongod's order."""
    c = client["rm080"][_name()]
    c.insert_many(
        [
            {"_id": {"b": 1}},
            {"_id": {"a": 2, "b": 1}},
            {"_id": {"a": [1]}},
            {"_id": {"a": 1}},
            {"_id": 3},
            {"_id": "s"},
        ]
    )
    return [d["_id"] for d in c.find().sort("_id", 1).batch_size(2)]


@pytest.mark.backlog_fixed("RM-080")
def test_id_sort_over_document_ids_is_in_mongods_order(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 orders document `_id`s field by field; this server's
    `_id` keys for documents keep an older encoding, so such a collection is
    not read by walking them."""
    assert _foreign_ids_in_order(rust_mongo) == _foreign_ids_in_order(mongod)


def _index_order(client: Any) -> list:
    c = client["rm081"][_name()]
    c.insert_one({"a": 1, "z": 1, "m": 1})
    c.create_index("z")
    c.create_index("a")
    c.create_index("m")
    return [i["name"] for i in c.list_indexes()]


@pytest.mark.backlog_fixed("RM-081")
def test_list_indexes_in_build_order(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists indexes in the order they were built."""
    assert _index_order(rust_mongo) == _index_order(mongod) == ["_id_", "z_1", "a_1", "m_1"]


def _duplicate_key_index(client: Any) -> Any:
    c = client["rm081"][_name()]
    c.insert_one({"_id": 1, "z": 1, "a": 1})
    c.create_index("z", unique=True)
    c.create_index("a", unique=True)
    got = mongo_answer(lambda: c.insert_one({"_id": 2, "z": 1, "a": 1}))
    return re.findall(r"index: (\S+)", str(got))


@pytest.mark.backlog_fixed("RM-081")
def test_duplicate_key_names_the_first_built_unique_index(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 checks unique indexes in build order: a document
    duplicating `z_1` (built first) and `a_1` is refused by `z_1`, not by
    the first in name order."""
    got, want = _duplicate_key_index(rust_mongo), _duplicate_key_index(mongod)
    assert got == want


def _aggregate_after_index_drop(client: Any) -> tuple:
    c = client["rm082"][_name()]
    c.insert_many([{"a": i} for i in range(20)])
    c.create_index("a")
    cur = c.aggregate([{"$match": {"a": {"$gte": 0}}}], batchSize=2, hint="a_1")
    next(cur)
    next(cur)
    c.drop_index("a_1")
    return code_of(mongo_answer(lambda: len(list(cur))))


@pytest.mark.backlog_fixed("RM-082")
def test_aggregate_cursor_after_its_index_is_dropped(rust_mongo: Any, mongod: Any) -> None:
    """What mongod 8.2.11 answers to the `getMore` of an `aggregate` whose
    `$match` reads an index dropped since."""
    assert _aggregate_after_index_drop(rust_mongo) == _aggregate_after_index_drop(mongod)


def _meta_projection(client: Any) -> list:
    c = client["rm083"][_name()]
    c.create_index("a")
    c.insert_one({"_id": 1, "a": 1})
    rid = c.find_one({}, {"r": {"$meta": "recordId"}})
    key = c.find_one({"a": 1}, {"k": {"$meta": "indexKey"}}, hint="a_1")
    return [sorted(rid), sorted(key)]


@pytest.mark.backlog_fixed("RM-083")
def test_meta_record_id_and_index_key_projections(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 adds the record id and the index key."""
    assert _meta_projection(rust_mongo) == _meta_projection(mongod)


def _meta_pipeline(client: Any, pipeline: list, index: dict | None = None) -> tuple:
    """The documents, or the error code (messages are this server's own)."""
    db = client["rm083"]
    name = _name()
    if index:
        db[name].create_index(list(index.items()))
    db[name].insert_many(
        [{"_id": i, "a": 3 - i, "loc": {"type": "Point", "coordinates": [i, 0]}} for i in range(3)]
    )
    command = {"aggregate": name, "pipeline": pipeline, "cursor": {}}
    ans = mongo_answer(lambda: db.command(command)["cursor"]["firstBatch"])
    return ans if ans[0] == "ok" else ans[:2]


@pytest.mark.backlog_fixed("RM-083")
@pytest.mark.parametrize("stage", ["$project", "$addFields"])
def test_meta_sort_key_in_aggregate(rust_mongo: Any, mongod: Any, stage: str) -> None:
    """mongod 8.2.11: `{$meta: "sortKey"}` after a `$sort` on `a` gives the
    key as an array (`[3]`), in `$project` and in `$addFields` alike."""
    pipeline = [{"$sort": {"a": 1}}, {stage: {"k": {"$meta": "sortKey"}}}]
    assert _meta_pipeline(rust_mongo, pipeline) == _meta_pipeline(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-083")
def test_group_keyed_on_meta(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 groups a `$group` keyed on `{$meta: "recordId"}`."""
    pipeline = [{"$group": {"_id": {"$meta": "recordId"}, "n": {"$sum": 1}}}]
    assert _meta_pipeline(rust_mongo, pipeline) == _meta_pipeline(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-083")
def test_meta_geo_near_distance_after_geo_near(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 gives `{$meta: "geoNearDistance"}` after a `$geoNear`."""
    pipeline = [
        {"$geoNear": {"near": {"type": "Point", "coordinates": [0, 0]}, "key": "loc"}},
        {"$project": {"d": {"$meta": "geoNearDistance"}}},
    ]
    index = {"loc": "2dsphere"}
    assert _meta_pipeline(rust_mongo, pipeline, index) == _meta_pipeline(mongod, pipeline, index)


def _dollar_hint_find(client: Any) -> tuple:
    db = client["rm083"]
    name = _name()
    db[name].insert_one({"a": 1})
    return code_of(mongo_answer(lambda: db.command({"find": name, "$hint": {"a": 1}})))


@pytest.mark.backlog_fixed("RM-083")
def test_find_refuses_an_unknown_dollar_field(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 refuses a `$`-prefixed field `find` does not know."""
    expected = _dollar_hint_find(mongod)
    assert expected[0] == "err"
    assert _dollar_hint_find(rust_mongo) == expected


# --------------------------------------------------- 7.072 transactions --


def _drop_under_read_txn(client: Any) -> tuple:
    db = client["rm084"]
    name = _name()
    db[name].insert_one({"_id": 1})
    with client.start_session() as s:
        s.start_transaction()
        db[name].find_one({}, session=s)
        ans = code_of(mongo_answer(lambda: db.command("drop", name, maxTimeMS=500)))
        s.abort_transaction()
    return (ans, name in db.list_collection_names())


@pytest.mark.backlog_fixed("RM-084")
def test_drop_waits_for_a_transaction_that_read(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11: a `drop` of a collection a transaction has read waits,
    answers 50 MaxTimeMSExpired at its `maxTimeMS`, and keeps the collection."""
    expected = _drop_under_read_txn(mongod_rs)
    assert expected == (("err", 50), True)
    assert _drop_under_read_txn(rust_mongo) == expected


def _drop_under_write_txn(client: Any) -> tuple:
    db = client["rm084"]
    name = _name()
    db[name].insert_one({"_id": 1})
    result: list = []
    with client.start_session() as s:
        s.start_transaction()
        db[name].insert_one({"_id": 2}, session=s)
        t = threading.Thread(
            target=lambda: result.append(
                code_of(mongo_answer(lambda: db.command("drop", name, maxTimeMS=500)))
            ),
            daemon=True,
        )
        t.start()
        t.join(timeout=5)
        answered_in_time = not t.is_alive()
        with contextlib.suppress(OperationFailure):
            s.commit_transaction()
        t.join(timeout=10)
    return (answered_in_time, result, name in db.list_collection_names())


@pytest.mark.backlog_fixed("RM-084")
def test_drop_under_a_transaction_that_wrote_honours_max_time(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 answers 50 at the drop's `maxTimeMS` (here 0.5 s, while
    the transaction is still open) and keeps the collection."""
    expected = _drop_under_write_txn(mongod_rs)
    assert expected == (True, [("err", 50)], True)
    assert _drop_under_write_txn(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-202")
def test_a_collection_made_in_two_transactions(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 lets a second transaction write to a collection a first
    one created and has not committed; the conflict, if any, comes at commit.
    This server holds the creating transaction's exclusive lock to its end,
    so the second transaction's insert times out (24)."""
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = client["rm202"]
        db.drop_collection("q")
        first = client.start_session()
        second = client.start_session()
        first.start_transaction()
        second.start_transaction()
        db.create_collection("q", session=first)
        answers.append(
            mongo_answer(
                lambda db=db, second=second: db.q.insert_one({"x": 1}, session=second).acknowledged
            )
        )
        for s in (first, second):
            mongo_answer(s.abort_transaction)
    got, want = answers
    assert want == ("ok", True)
    assert got == want


_FAM = {"findAndModify": "c", "query": {"_id": 1}, "update": {"$inc": {"v": 1}}}
_FAM_RETRIES = {
    "update then new": (_FAM, {**_FAM, "new": True}),
    "new then old": ({**_FAM, "new": True}, _FAM),
    "update then remove": (_FAM, {"findAndModify": "c", "query": {"_id": 1}, "remove": True}),
    "remove then update": ({"findAndModify": "c", "query": {"_id": 2}, "remove": True}, _FAM),
    "upsert then upsert": (
        {"findAndModify": "c", "query": {"_id": 7}, "update": {"$set": {"v": 1}}, "upsert": True},
        {
            "findAndModify": "c",
            "query": {"_id": 8},
            "update": {"$set": {"v": 1}},
            "upsert": True,
            "new": True,
        },
    ),
    "insert then upsert": (
        {"insert": "c", "documents": [{"_id": 9, "w": 1}]},
        {
            "findAndModify": "c",
            "query": {"_id": 9},
            "update": {"$set": {"v": 1}},
            "upsert": True,
            "new": True,
        },
    ),
    "update statement then findAndModify": (
        {"update": "c", "updates": [{"q": {"_id": 1}, "u": {"$inc": {"v": 1}}}]},
        _FAM,
    ),
    "delete statement then remove": (
        {"delete": "c", "deletes": [{"q": {"_id": 2}, "limit": 1}]},
        {"findAndModify": "c", "query": {"_id": 2}, "remove": True},
    ),
}


_FAM_TXN = iter(range(1_000_000, 2_000_000))


def _fam_retry(client: Any, first: dict, second: dict) -> Any:
    # Writes of its own without transaction numbers, and numbers that only
    # rise: the session a client starts may be one an earlier write used.
    host, port = client.address
    client = pymongo.MongoClient(host, port, retryWrites=False, directConnection=True)
    db = client["rm203"]
    db.drop_collection("c")
    db.c.insert_many([{"_id": 1, "v": 1}, {"_id": 2, "v": 2}])
    number = Int64(next(_FAM_TXN))
    with client.start_session() as s:
        db.command({**first, "txnNumber": number}, session=s)
        answer = mongo_answer(lambda: db.command({**second, "txnNumber": number}, session=s))
    client.close()
    if answer[0] == "err":
        return answer[:2]
    reply = answer[1]
    return (reply.get("lastErrorObject"), reply.get("value"), reply.get("retriedStmtId"))


@pytest.mark.backlog_fixed("RM-203")
def test_a_retried_find_and_modify_answers_from_what_the_first_wrote(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 decides a retried findAndModify from the write the
    first execution made (`validateFindAndModifyRetryability`): an insert
    answers an upsert, an update answers with the document it kept whatever
    `new` asks, an update statement kept none (40611 / 40612), a delete
    answers only a remove."""
    for label, (first, second) in _FAM_RETRIES.items():
        assert _fam_retry(rust_mongo, first, second) == _fam_retry(mongod_rs, first, second), label
