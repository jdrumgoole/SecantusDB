"""An `$expr` that fails while a plan is chosen, and what was found beside it
(RM-937, 2026-12-01)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import fresh

FAILING = {"$gt": [{"$add": ["$c", 1]}, 0]}
TRIAL = "error while multiplanner was selecting best plan :: caused by :: "
MESSAGE = "$add only supports numeric or date types, not string"
SET = {"$set": {"q": 1}}

QUERIES = {
    "and": {"a": 1, "b": {"$gt": 2}, "$expr": FAILING},
    "or": {"a": 1, "$or": [{"b": {"$gt": 2}, "$expr": FAILING}, {"b": 77}]},
    "rooted_or": {"$or": [{"a": 1, "b": {"$gt": 2}, "$expr": FAILING}, {"b": 3, "a": 1}]},
}


def seed(db: Any, bad: int | None, indexes: tuple = ("a", "b"), count: int = 1000) -> None:
    db.g.drop()
    db.g.insert_many(
        [
            {"_id": i, "a": 1 if i % 2 else 2, "b": i % 10, "c": "x" if i == bad else 1}
            for i in range(count)
        ]
    )
    for field in indexes:
        db.g.create_index(field)


def commands(q: dict) -> dict[str, dict]:
    find = {"find": "g", "filter": q}
    match = {"$match": q}

    def update(**more: Any) -> dict:
        return {"update": "g", "updates": [{"q": q, "u": SET, **more}]}

    def aggregate(*stages: dict) -> dict:
        return {"aggregate": "g", "pipeline": [match, *stages], "cursor": {}}

    return {
        "find": find,
        "find_limit": {**find, "limit": 1},
        "find_sort": {**find, "sort": {"b": 1}},
        "count": {"count": "g", "query": q},
        "distinct": {"distinct": "g", "key": "c", "query": q},
        "aggregate": aggregate(),
        "aggregate_sort": aggregate({"$sort": {"b": 1}}),
        "group": aggregate({"$group": {"_id": "$b"}}),
        "explain": {"explain": find, "verbosity": "queryPlanner"},
        "explain_aggregate": {"explain": aggregate(), "verbosity": "queryPlanner"},
        "explain_delete": {
            "explain": {"delete": "g", "deletes": [{"q": q, "limit": 0}]},
            "verbosity": "executionStats",
        },
        "update": update(),
        "update_many": update(multi=True),
        "update_sort": update(sort={"b": 1}),
        "find_and_modify": {"findAndModify": "g", "query": q, "update": SET},
        "find_and_modify_sort": {
            "findAndModify": "g",
            "query": q,
            "sort": {"b": 1},
            "update": SET,
        },
        "delete": {"delete": "g", "deletes": [{"q": q, "limit": 1}]},
        "delete_many": {"delete": "g", "deletes": [{"q": q, "limit": 0}]},
    }


def failure(reply: dict) -> tuple | None:
    """A reply's code and message, its write error's included."""
    for error in (reply, *reply.get("writeErrors", [])):
        if "errmsg" in error:
            return error["code"], error["errmsg"]
    return None


def left(db: Any) -> tuple:
    """The documents a write changed, and how many there are."""
    return sorted(d["_id"] for d in db.g.find({"q": 1})), db.g.count_documents({})


@pytest.mark.backlog_fixed("RM-937")
@pytest.mark.parametrize("count", [1000, 4000], ids=["small", "large"])
@pytest.mark.parametrize("bad", [5, 13])
@pytest.mark.parametrize("name", QUERIES)
def test_an_expr_that_fails_in_a_trial_fails_the_command(
    rust_mongo: Any, mongod: Any, name: str, bad: int, count: int
) -> None:
    """mongod 8.2.11 fails each command whose trial meets the document under
    the trial's prefix alone, an explain's and a `$group`'s included, and
    answers one whose trial ends before it (measured 2026-12-01). This
    server read past it in the trial: it wrote, explained, or failed under
    its executor's prefix. (A `distinct` beside a contained `$or`: RM-974.)"""

    def answers(client: Any) -> dict:
        db = client[fresh("trial_fails")]
        out = {}
        try:
            seed(db, bad, count=count)
            for what, command in commands(QUERIES[name]).items():
                if (name, what) == ("or", "distinct"):
                    continue
                before = left(db)
                found = failure(db.command(command, check=False))
                after = left(db)
                out[what] = found, after
                if after != before:
                    seed(db, bad, count=count)
            return out
        finally:
            client.drop_database(db.name)

    want = answers(mongod)
    assert want["find"] == ((14, TRIAL + MESSAGE), ([], count))
    assert answers(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-937")
@pytest.mark.parametrize(
    "what", ["find", "find_limit", "count", "group", "update_many", "find_and_modify"]
)
@pytest.mark.parametrize("name", ["and", "rooted_or"])
def test_an_expr_that_fails_in_the_cached_plan_has_no_prefix(
    rust_mongo: Any, mongod: Any, name: str, what: str
) -> None:
    """mongod 8.2.11 runs the plan cache's active plan before the command,
    and sends what it fails with as it is, in the engine it runs in; the
    entry stays. A rooted `$or`'s cached branch is not run so (measured
    2026-12-01). This server put its executor's prefix on it."""

    def answer(client: Any) -> tuple:
        db = client[fresh("cached_fails")]
        try:
            seed(db, None)
            command = commands(QUERIES[name])[what]
            for _ in range(3):
                db.command(command)
            db.g.update_one({"_id": 5}, {"$set": {"c": "x"}})
            found = failure(db.command(command, check=False))
            if found:
                found = found[0], found[1].replace(db.name, "db")
            entries = sorted(
                (e["isActive"], e["works"]) for e in db.g.aggregate([{"$planCacheStats": {}}])
            )
            return found, entries
        finally:
            client.drop_database(db.name)

    want = answer(mongod)
    if (name, what) == ("and", "find"):
        assert want[0] == (14, MESSAGE)
    assert answer(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-937")
def test_a_trial_reads_the_commands_variables(rust_mongo: Any, mongod: Any) -> None:
    """An explain's trial runs an `$expr` with the command's `let` (measured
    8.2.11, 2026-12-01): one that reads it does not fail for want of it."""
    q = {"a": 1, "b": {"$gt": 2}, "$expr": {"$gt": [{"$add": ["$c", "$$v"]}, 0]}}
    let = {"let": {"v": 1}}
    asked = [
        {"find": "g", "filter": q, **let},
        {"aggregate": "g", "pipeline": [{"$match": q}], "cursor": {}, **let},
        {"update": "g", "updates": [{"q": q, "u": SET}], **let},
    ]

    def answers(client: Any, bad: int | None) -> list:
        db = client[fresh("trial_let")]
        try:
            seed(db, bad)
            return [failure(db.command({"explain": c}, check=False)) for c in asked]
        finally:
            client.drop_database(db.name)

    for bad, want in ((None, None), (5, (14, TRIAL + MESSAGE))):
        assert answers(mongod, bad) == [want] * 3
        assert answers(rust_mongo, bad) == [want] * 3


@pytest.mark.backlog_fixed("RM-1029")
@pytest.mark.parametrize("bad", [3, 13], ids=["before_the_match", "after_it"])
@pytest.mark.parametrize("indexes", [("a",), ()], ids=["one_index", "no_index"])
def test_a_write_of_one_reads_to_its_match_and_no_further(
    rust_mongo: Any, mongod: Any, indexes: tuple, bad: int
) -> None:
    """With one plan, mongod 8.2.11 fails a write whose plan runs a failing
    `$expr` on a document before the match, and writes nothing; one after the
    match is not read, but under a sort (measured 2026-12-01). This server's
    update and delete dropped the first error and wrote document 5, and its
    `findAndModify` failed on a document past its match."""
    q = {"a": 1, "b": 5, "$expr": FAILING}
    names = ["update", "update_sort", "find_and_modify", "find_and_modify_sort", "delete"]

    def answers(client: Any) -> dict:
        db = client[fresh("one_plan")]
        out = {}
        try:
            for what in names:
                seed(db, bad, indexes)
                found = failure(db.command(commands(q)[what], check=False))
                out[what] = found, left(db)
            # An unordered batch goes on past the statement that failed.
            seed(db, bad, indexes)
            updates = [{"q": q, "u": SET}, {"q": {"_id": 0}, "u": SET}]
            batch = {"update": "g", "updates": updates, "ordered": False}
            out["unordered"] = failure(db.command(batch, check=False)), left(db)
            return out
        finally:
            client.drop_database(db.name)

    want = answers(mongod)
    assert (want["update"][0] is not None) == (bool(indexes) and bad == 3)
    assert answers(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-974")
def test_a_distinct_beside_a_contained_or_fails_in_its_trial(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 has two plans for it and fails in their trial (measured
    2026-12-01); this server had one, and failed as it ran."""
    answers = []
    for client in (mongod, rust_mongo):
        db = client[fresh("distinct_or")]
        try:
            seed(db, 5)
            command = {"distinct": "g", "key": "b", "query": QUERIES["or"]}
            answers.append(failure(db.command(command, check=False)))
        finally:
            client.drop_database(db.name)
    assert answers[0] == (14, TRIAL + MESSAGE)
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-1030")
def test_an_upsert_with_an_expr_is_refused_whatever_matches(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 refuses it before it reads (224), though a document
    matches (measured 2026-12-01); this server updated the match."""
    q = {"a": 1, "$expr": {"$gt": ["$b", 2]}}
    answers = []
    for client in (mongod, rust_mongo):
        db = client[fresh("upsert_expr")]
        try:
            seed(db, None, ())
            update = {"update": "g", "updates": [{"q": q, "u": SET, "upsert": True}]}
            answers.append((failure(db.command(update, check=False)), left(db)))
        finally:
            client.drop_database(db.name)
    assert answers[0] == (
        (224, "$expr is not allowed in the query predicate for an upsert"),
        ([], 1000),
    )
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-1031")
def test_a_rooted_or_of_one_index_with_an_expr_is_one_scan(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reads both branches, which share `a: 1`, through one
    scan of `a_1` under a FETCH that tests the `$or` (measured 2026-12-01);
    this server had an OR of two scans of it, and then sorted the `$or`'s
    filters where mongod keeps them in branch order."""

    def plan(client: Any) -> dict:
        db = client[fresh("rooted_or")]
        try:
            seed(db, None, ("a",))
            explained = db.command(
                {"explain": {"find": "g", "filter": QUERIES["rooted_or"]}},
                verbosity="queryPlanner",
            )
            return explained["queryPlanner"]["winningPlan"]
        finally:
            client.drop_database(db.name)

    want = plan(mongod)
    assert want["inputStage"]["stage"] == "FETCH"
    assert plan(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-1031")
def test_a_rooted_or_of_one_index_runs_its_expr_where_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    """With the `$expr` failing on one document, a `find` with a `batchSize`
    of 2 and a delete of many give mongod 8.2.11's answers (measured
    2026-12-05): both read the one scan, so they test the `$expr` on the
    same documents."""
    q = QUERIES["rooted_or"]

    def answers(client: Any) -> list:
        db = client[fresh("rooted_or_runs")]
        try:
            seed(db, 7, ("a",))
            first = db.command({"find": "g", "filter": q, "batchSize": 2}, check=False)
            found = failure(first) or [d["_id"] for d in first["cursor"]["firstBatch"]]
            seed(db, 7, ("a",))
            deleted = db.command({"delete": "g", "deletes": [{"q": q, "limit": 0}]}, check=False)
            gone = failure(deleted) and failure(deleted)[0], deleted.get("n")
            return [found, gone, db.g.count_documents({})]
        finally:
            client.drop_database(db.name)

    assert answers(rust_mongo) == answers(mongod)
