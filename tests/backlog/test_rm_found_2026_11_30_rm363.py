"""Found while working RM-363 (2026-11-30)."""

from __future__ import annotations

import datetime
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.backlog.opdebug import fresh


@pytest.mark.backlog_fixed("RM-918")
@pytest.mark.parametrize("direction", [-1, 2])
def test_a_natural_hint_on_a_time_series_collection_gives_its_direction(
    rust_mongo: Any, mongod: Any, direction: int
) -> None:
    """mongod 8.2.11 reads the buckets backward under `{$natural: -1}`, and
    refuses a direction other than 1 and -1 (measured 2026-11-30). This
    server read them forward for both. Each series is in a window of its
    own: mongod orders the buckets of one window differently from run to
    run (five runs gave four orders, 2026-12-01)."""

    def read(client: Any) -> Any:
        db = client["rm363_natural"]
        client.drop_database(db.name)
        db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
        base = datetime.datetime(2024, 1, 1)
        db.ts.insert_many(
            [
                {"t": base + datetime.timedelta(hours=2 * (i % 5), seconds=i), "m": i % 5, "v": i}
                for i in range(30)
            ]
        )
        command = {"find": "ts", "filter": {}, "hint": {"$natural": direction}}
        answer = mongo_answer(lambda: [d["v"] for d in db.command(command)["cursor"]["firstBatch"]])
        client.drop_database(db.name)
        return answer

    assert read(rust_mongo) == read(mongod)


@pytest.mark.backlog_fixed("RM-935")
@pytest.mark.parametrize(
    "group",
    [{"_id": {"x": "$m"}}, {"_id": {"x": "$m"}, "a": {"$first": "$v"}}, {"_id": "$m"}],
    ids=["covered", "fetched", "path"],
)
def test_a_covered_distinct_scan_groups_a_missing_field_as_null(
    rust_mongo: Any, mongod: Any, group: dict
) -> None:
    """mongod 8.2.11 answers `{x: null}` for a document with no `m` when
    its DISTINCT_SCAN is covered, and `{}` when it fetches (measured
    2026-11-30). This server answered `{}` for both."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client[fresh("distinct_null")]
        try:
            db.g.create_index("m")
            db.g.insert_many([{"v": 1}, {"m": 1, "v": 2}])
            answers.append(list(db.g.aggregate([{"$group": group}])))
        finally:
            client.drop_database(db.name)
    assert answers[0] == answers[1]


def _failing_expr_write(client: Any, bad: int, many: bool) -> Any:
    """What a contested write whose `$expr` fails on document `bad` left."""
    db = client[fresh("expr_fails")]
    try:
        db.g.create_index("a")
        db.g.create_index("b")
        db.g.insert_many(
            [
                {"_id": i, "a": 1 if i % 2 else 2, "b": i % 10, "c": "x" if i == bad else 1}
                for i in range(1000)
            ]
        )
        q = {"a": 1, "b": {"$gt": 2}, "$expr": {"$gt": [{"$add": ["$c", 1]}, 0]}}
        out = db.command(
            {"update": "g", "updates": [{"q": q, "u": {"$set": {"q": 1}}, "multi": many}]},
            check=False,
        )
        return [e["code"] for e in out.get("writeErrors", [])], db.g.count_documents({"q": 1})
    finally:
        client.drop_database(db.name)


@pytest.mark.backlog_fixed("RM-936")
def test_an_expr_is_run_on_documents_another_predicate_leaves_out(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 runs the `$expr` of `{a: 1, b: {$gt: 2}, $expr}` on
    document 401 (`b: 1`), which fails the update after 160 documents
    (measured 2026-11-30). This server tested `b` first and updated 400."""
    want = _failing_expr_write(mongod, 401, True)
    assert want == ([14], 160)
    assert _failing_expr_write(rust_mongo, 401, True) == want


_FAILING = {"$gt": [{"$add": ["$c", 1]}, 0]}


@pytest.mark.backlog_fixed("RM-936")
@pytest.mark.parametrize(
    "indexes", [("a", "b"), ("a",), ()], ids=["contested", "one_index", "no_index"]
)
@pytest.mark.parametrize("bad", [401, 402], ids=["b_fails", "a_fails"])
@pytest.mark.parametrize(
    "q",
    [
        {"a": 1, "b": {"$gt": 2}, "$expr": _FAILING},
        {"$expr": _FAILING, "a": 1, "b": {"$gt": 2}},
        {"$and": [{"$expr": _FAILING}, {"a": 1}, {"b": {"$gt": 2}}]},
    ],
    ids=["expr_last", "expr_first", "and"],
)
def test_an_expr_is_run_in_the_plans_order_not_the_filters(
    rust_mongo: Any, mongod: Any, indexes: tuple, bad: int, q: dict
) -> None:
    """mongod 8.2.11 runs a filter in the order `explain` prints it: an
    `$expr` before what a FETCH has left to test, and last in a COLLSCAN,
    wherever the filter has it (measured 2026-12-01). This server ran the
    filter as written, so it answered where mongod fails and failed where
    mongod answers. Whether each command fails is compared, not the error's
    prefix (RM-937)."""

    def answers(client: Any) -> dict:
        db = client[fresh("expr_order")]
        try:
            for field in indexes:
                db.g.create_index(field)
            db.g.insert_many(
                [
                    {"_id": i, "a": 1 if i % 2 else 2, "b": i % 10, "c": "x" if i == bad else 1}
                    for i in range(1000)
                ]
            )
            find = {"find": "g", "filter": q, "batchSize": 2000}
            reads = {
                "find": find,
                "sort": {**find, "sort": {"c": 1}},
                "count": {"count": "g", "query": q},
                "distinct": {"distinct": "g", "key": "b", "query": q},
                "group": {
                    "aggregate": "g",
                    "pipeline": [{"$match": q}, {"$group": {"_id": "$b"}}],
                    "cursor": {},
                },
                # Last: it writes.
                "findAndModify": {
                    "findAndModify": "g",
                    "query": q,
                    "sort": {"_id": -1},
                    "update": {"$set": {"q": 1}},
                },
            }
            out: dict = {}
            for name, command in reads.items():
                reply = db.command(command, check=False)
                first = reply.get("cursor", {}).get("firstBatch", [])
                value = reply.get("value") or {}
                values = sorted(reply.get("values", []))
                out[name] = (
                    reply.get("code"),
                    reply.get("n"),
                    len(first),
                    values,
                    value.get("_id"),
                )
            deleted = db.command({"delete": "g", "deletes": [{"q": q, "limit": 0}]}, check=False)
            errors = [e["code"] for e in deleted.get("writeErrors", [])]
            out["delete"] = (errors, db.g.count_documents({}))
            return out
        finally:
            client.drop_database(db.name)

    want = answers(mongod)
    fails = bool(indexes) and bad == 401
    assert want["find"][0] == (14 if fails else None)
    assert answers(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-937")
def test_an_expr_that_fails_in_the_trial_fails_a_write_of_one(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's trial reads document 5, whose `$expr` fails, and the
    update writes nothing (measured 2026-11-30). This server updated
    document 3."""
    want = _failing_expr_write(mongod, 5, False)
    assert want == ([14], 0)
    assert _failing_expr_write(rust_mongo, 5, False) == want


@pytest.mark.backlog_fixed("RM-938")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$limit": 7}, {"$group": {"_id": None, "s": {"$sum": "$v"}}}],
        [{"$sort": {"m": 1, "t": 1}}, {"$group": {"_id": "$m", "a": {"$last": "$v"}}}],
    ],
    ids=["limit", "sort"],
)
def test_a_time_series_group_names_its_plan_and_engine(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """mongod 8.2.11's profile entry says `COLLSCAN` and `classic` for both
    (measured 2026-11-30). This server said `sbe`, and `IXSCAN` for the
    `$sort`."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client[fresh("ts_plan")]
        try:
            db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
            base = datetime.datetime(2024, 1, 1)
            db.ts.insert_many(
                [{"t": base + datetime.timedelta(seconds=i), "m": i % 5, "v": i} for i in range(30)]
            )
            db.command("profile", 2)
            list(db.ts.aggregate(pipeline, comment="plan"))
            db.command("profile", 0)
            entry = db["system.profile"].find_one({"command.comment": "plan"}) or {}
            answers.append((entry.get("planSummary"), entry.get("queryFramework")))
        finally:
            client.drop_database(db.name)
    assert answers[1] == ("COLLSCAN", "classic")
    assert answers[0] == answers[1]


@pytest.mark.backlog_fixed("RM-939")
def test_a_contested_or_with_an_expr_names_each_branch_it_tried(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11's entry for an aggregate of an `$or` with an `$expr`
    says `IXSCAN { a: 1 }, IXSCAN { b: 1 }` (measured 2026-11-30). This
    server said `IXSCAN { a: 1 }, IXSCAN { a: 1 }`."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client[fresh("expr_or")]
        try:
            db.g.create_index("a")
            db.g.create_index("b")
            db.g.insert_many([{"_id": i, "a": 1 if i % 2 else 2, "b": i % 10} for i in range(1000)])
            first = {"a": 1, "b": {"$gt": 2}, "$expr": {"$gt": ["$b", "$$lim"]}}
            match = {"$match": {"$or": [first, {"b": 3, "a": 1}]}}
            db.command("profile", 2)
            list(db.g.aggregate([match], comment="plan", let={"lim": 4}))
            db.command("profile", 0)
            entry = db["system.profile"].find_one({"command.comment": "plan"}) or {}
            answers.append(entry.get("planSummary"))
        finally:
            client.drop_database(db.name)
    assert answers[1] == "IXSCAN { a: 1 }, IXSCAN { b: 1 }"
    assert answers[0] == answers[1]
