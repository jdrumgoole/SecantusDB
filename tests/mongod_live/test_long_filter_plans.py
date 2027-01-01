"""Planning and caching a filter of many clauses, against mongod 8.2.

An `$and` of n `$or`s was sorted, deduplicated and enumerated clause against
clause, every way of reading it through an index was built, and the plan
cache kept the filter once for each candidate plan: 800 `$or`s over two
indexes took 5 seconds and 2 GB, and each new shape kept 150 MB (found with
issue #2984; measured 8.2.12, 2026-12-30). mongod tries at most 64 plans, and
a new cache entry drops its debug information once the caches hold
`internalQueryCacheMaxSizeBytesBeforeStripDebugInfo`.
"""

from __future__ import annotations

from typing import Any

import pymongo
import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.server_cost import cost

_STRIP = "internalQueryCacheMaxSizeBytesBeforeStripDebugInfo"
_ENTRIES = "internalQueryCacheMaxEntriesPerCollection"


def _answer(run: Any) -> Any:
    try:
        return run()
    except pymongo.errors.OperationFailure as e:
        return (e.code, (e.details or {}).get("errmsg"))


def _fresh(client: Any, name: str, indexes: tuple = ("a", "b")) -> Any:
    client.drop_database(name)
    db = client[name]
    db.c.insert_many([{"_id": i, "a": i, "b": i, "c": i % 3} for i in range(5)])
    for field in indexes:
        db.c.create_index(field)
    return db


def _ors(n: int) -> dict:
    return {"$and": [{"$or": [{"a": i}, {"b": i}]} for i in range(n)]}


def _planner(db: Any, filter: dict, **find: Any) -> dict:
    explained = db.command(
        "explain", {"find": "c", "filter": filter, **find}, verbosity="queryPlanner"
    )["queryPlanner"]
    return {k: explained[k] for k in ("parsedQuery", "winningPlan", "rejectedPlans")}


@pytest.mark.parametrize("n", [3, 5, 6, 7, 8, 12, 60, 200])
def test_an_and_of_ors_tries_the_plans_mongod_tries(rust_mongo: Any, mongod_rs: Any, n: int):
    """At most 64 of them, in mongod's order."""
    ours, theirs = (_planner(_fresh(c, "long_ors"), _ors(n)) for c in (rust_mongo, mongod_rs))
    same(len(ours["rejectedPlans"]), len(theirs["rejectedPlans"]))
    same(ours, theirs)


@pytest.mark.parametrize("n", [6, 8, 60])
def test_an_and_of_ors_with_a_sort(rust_mongo: Any, mongod_rs: Any, n: int):
    """The walks of the sort's index come beside the 64."""
    ours, theirs = (
        _planner(_fresh(c, "long_sorted"), _ors(n), sort={"a": 1}) for c in (rust_mongo, mongod_rs)
    )
    same(ours, theirs)


@pytest.mark.parametrize("sort", [{"a": 1}, {"b": -1}, {"c": 1}], ids=str)
@pytest.mark.parametrize("indexes", [("a", "b"), ("a", "b", "c")], ids=str)
@pytest.mark.parametrize(
    "filter",
    [
        {**_ors(3), "c": 1},
        {**_ors(3), "a": {"$gte": 0}},
        {"$and": [*_ors(2)["$and"], {"a": {"$gte": 9}}, {"b": {"$gte": 9}}]},
        {"$and": [{"$or": [{"a": {"$gte": 1}}, {"b": 3}]}, {"$or": [{"a": 2}, {"b": {"$lt": 3}}]}]},
    ],
    ids=str,
)
def test_the_backup_of_a_blocking_winner_comes_second(
    rust_mongo: Any, mongod_rs: Any, filter: dict, indexes: tuple, sort: dict
):
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = _fresh(client, "long_backup", indexes)
        db.c.create_index([("a", 1), ("b", 1)])
        answers.append(_planner(db, filter, sort=sort))
    ours, theirs = answers
    same(ours, theirs)


@pytest.mark.parametrize(
    "filter",
    [
        {"$and": [{"c": 1}, {"a": 2}, {"c": 1}, {"b": {"$gt": 1}}, {"a": 2}]},
        {"$and": [{"a": {"$gt": 1}}, {"a": {"$lt": 3}}, {"a": 1}, {"a": {"$gt": 1.0}}]},
        {"$or": [{"z": 1}, {"y": 2, "x": 1}, {"x": 1, "y": 2}, {"z": 1}, {"w": {"$in": [3, 1]}}]},
        {"$or": [{"z": 1}, {"z": 1.0}, {"z": "1"}, {"z": None}, {"z": {"$exists": True}}]},
        {"$nor": [{"z": 2}, {"a": 1}, {"z": 2}, {"$and": [{"q": 1}, {"p": 1}]}]},
        {"$and": [{"$or": [{"z": 1}, {"y": 1}]}, {"$or": [{"y": 1}, {"z": 1}]}, {"x": 5}]},
        {"$and": [{"x": {"$in": [1, 2]}}, {"x": {"$in": [2, 1]}}, {"x": {"$in": [1, 2, 2]}}]},
        {"$or": [{"z": {"$elemMatch": {"q": 1, "p": 2}}}, {"z": {"$elemMatch": {"p": 2, "q": 1}}}]},
    ],
    ids=str,
)
def test_clauses_are_sorted_and_deduplicated_as_mongod_does(
    rust_mongo: Any, mongod_rs: Any, filter: dict
):
    ours, theirs = (_planner(_fresh(c, "long_order", ()), filter) for c in (rust_mongo, mongod_rs))
    same(ours, theirs)


def _took(db: Any, filter: dict, times: int = 10) -> float:
    """The server's CPU time for `times` of the query, the least of three: Linux
    counts it in steps of 10 ms, and one short query took one step (CI,
    2027-01-01). A query over `slowms` is planned once more for its
    log line, which doubles its time and falls between the two lengths these
    tests compare: no query here is slow enough to be logged."""
    before = db.command("profile", 0, slowms=600_000)["slowms"]
    try:

        def run() -> None:
            for _ in range(times):
                db.command("find", "c", filter=filter)

        return cost(db.client, run).cpu
    finally:
        db.command("profile", 0, slowms=before)


@pytest.mark.parametrize("indexes", [(), ("a", "b")], ids=["no index", "two indexes"])
def test_a_long_filter_costs_in_step_with_its_length(rust_mongo: Any, indexes: tuple):
    """Four times the clauses cost four times as much, not sixteen."""
    db = _fresh(rust_mongo, "long_cost", indexes)
    # Planned over two indexes, one query takes long enough to measure.
    times = 1 if indexes else 10
    small, large = (_took(db, _ors(n), times) for n in (500, 2000))
    assert large < 9 * small, (small, large)


def test_a_long_or_costs_in_step_with_its_length(rust_mongo: Any):
    db = _fresh(rust_mongo, "long_or", ())

    def filter(n: int) -> dict:
        return {"$or": [{f"f{j}": i for j in range(10)} for i in range(n)]}

    small, large = (_took(db, filter(n)) for n in (500, 2000))
    assert large < 9 * small, (small, large)


def _entries(db: Any) -> list:
    """Every entry: its fields, its size, and what its debug part says."""
    out = []
    for e in db.c.aggregate([{"$planCacheStats": {}}]):
        for volatile in ("timeOfCreation", "host", "solutionHash"):
            e.pop(volatile)
        for stats in e.get("creationExecStats", []):
            stats.pop("executionTimeMillisEstimate", None)
            _untimed(stats["executionStages"])
        out.append(e)
    return sorted(out, key=lambda e: e["planCacheKey"])


def _untimed(stage: dict) -> None:
    stage.pop("executionTimeMillisEstimate", None)
    for below in [stage.get("inputStage"), *stage.get("inputStages", [])]:
        if below:
            _untimed(below)


def test_the_entry_of_an_and_of_ors(rust_mongo: Any, mongod_rs: Any):
    """What the trial did, for every candidate, as mongod keeps it.

    With time-based yields off: on a busy machine either server can yield
    once during the trial, and every stage's `saveState` / `restoreState`
    counts it (seen of mongod, 2026-12-31)."""
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = _fresh(client, "long_entry")
        _with(
            client,
            "internalQueryExecYieldPeriodMS",
            86_400_000,
            lambda db=db: list(db.c.find(_ors(6))),
        )
        answers.append(_entries(db))
    ours, theirs = answers
    same(ours, theirs)


def _with(client: Any, parameter: str, value: Any, run: Any) -> Any:
    was = client.admin.command("setParameter", 1, **{parameter: value})["was"]
    try:
        return run()
    finally:
        client.admin.command("setParameter", 1, **{parameter: was})


def _strip_run(client: Any) -> dict:
    """Entries made at different limits, and what each kept."""
    db = _fresh(client, "long_strip")
    shapes = [{"a": 1, "b": 1}, {"a": {"$gt": 0}, "b": 1}, {"a": 1, "b": {"$lt": 9}}]
    out: dict = {}

    def kept() -> list:
        return [
            (sorted(e), e["estimatedSizeBytes"], e["isActive"])
            for e in sorted(_entries(db), key=lambda e: (e["estimatedSizeBytes"], e["isActive"]))
        ]

    def fill() -> list:
        db.command("planCacheClear", "c")
        for shape in shapes:
            list(db.c.find(shape))
        return kept()

    def others() -> int:
        """The caches the rest of the suite left on this server."""
        db.command("planCacheClear", "c")
        for name in client.list_database_names():
            if name not in ("admin", "config", "local"):
                for coll in client[name].list_collection_names(filter={"type": "collection"}):
                    client[name].command("planCacheClear", coll)
        return 0

    others()
    out["unset"] = fill()
    one = out["unset"][0][1]
    out["none"] = _with(client, _STRIP, 0, fill)
    for name, limit in (("one short", one - 1), ("one", one), ("one and a byte", one + 1)):
        out[name] = _with(client, _STRIP, limit, fill)

    def again() -> list:
        """One shape three times: its own entry counts when it is replaced."""
        db.command("planCacheClear", "c")
        seen = []
        for _ in range(3):
            list(db.c.find(shapes[0]))
            seen.append(kept())
        return seen

    out["rewritten"] = _with(client, _STRIP, 1, again)
    out["left alone"] = kept()
    return out


def test_an_entry_drops_its_debug_information_past_the_limit(rust_mongo: Any, mongod_rs: Any):
    ours, theirs = _strip_run(rust_mongo), _strip_run(mongod_rs)
    for name in theirs:
        same([name, ours[name]], [name, theirs[name]])
    assert any("createdFromQuery" not in fields for fields, _, _ in theirs["none"])
    assert all("createdFromQuery" in fields for fields, _, _ in theirs["unset"])


@pytest.mark.parametrize("limit", [0, 1, 2, 3])
def test_a_collection_keeps_so_many_entries(rust_mongo: Any, mongod_rs: Any, limit: int):
    def run(client: Any) -> list:
        db = _fresh(client, "long_entries", ("a", "b", "c"))

        def fill() -> list:
            for shape in ({"a": 1, "b": 1}, {"a": 1, "c": 1}, {"b": 1, "c": 1}, {"a": 1, "b": 1}):
                list(db.c.find(shape))
            return sorted((e["planCacheKey"], e["isActive"]) for e in _entries(db))

        # The cache already made keeps its size; the next index makes another.
        def before_and_after() -> list:
            kept = fill()
            db.c.create_index("d")
            return [kept, fill()]

        return _with(client, _ENTRIES, limit, before_and_after)

    same(run(rust_mongo), run(mongod_rs))


@pytest.mark.parametrize("name", [_STRIP, _ENTRIES])
def test_the_parameters_take_what_mongod_takes(rust_mongo: Any, mongod_rs: Any, name: str):
    def run(client: Any) -> list:
        admin = client.admin
        was = admin.command("getParameter", 1, **{name: 1})[name]
        out = [was]
        try:
            for value in (-1, 0, 1.5, "x", None, True, 2**31, 2**63 - 1, 1e30, [1]):
                out.append(
                    _answer(
                        lambda v=value: admin.command("setParameter", 1, **{name: v}).get("was")
                    )
                )
                out.append(admin.command("getParameter", 1, **{name: 1})[name])
        finally:
            admin.command("setParameter", 1, **{name: was})
        return out

    same(run(rust_mongo), run(mongod_rs))
