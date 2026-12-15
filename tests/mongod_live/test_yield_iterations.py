"""`internalQueryExecYieldIterations` against a live mongod 8.2 (RM-355).

mongod's `PlanYieldPolicy` asks its `ElapsedTracker` whether to yield before
each `work()` call of a plan executor. With the iterations parameter set the
tracker says yes every that-many calls, whatever the clock says, and each
yield returns the operation's locks, its flow control ticket and its
execution ticket, and takes them again. Each test runs the same thing on
both servers and compares the answers, with the period set out of reach so
that only the iterations yield.

Left out, and in `tasks/backlog-rust-mongodb.md` under RM-355: the pipelines
mongod runs in SBE, whose executor also works once per row it returns and a
last time at its end (a `$group` of three groups over `n` documents pings
`n + 5` times, a `count_documents` `n + 3`).
"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from typing import Any

import pytest

from tests.backlog.opdebug import logged

from .conftest import same

_PARAMETER = "internalQueryExecYieldIterations"
_PERIOD = "internalQueryExecYieldPeriodMS"
_NEVER = 86_400_000


@pytest.fixture
def servers(rust_mongo: Any, mongod_rs: Any) -> Iterator[dict[str, Any]]:
    """Both servers, the two parameters put back afterwards."""
    both = {"rust": rust_mongo, "mongod": mongod_rs}
    was = {
        name: c.admin.command("setParameter", 1, **{_PERIOD: _NEVER})["was"]
        for name, c in both.items()
    }
    # A server's first retryable write reads its session's history, which
    # mongod counts as one admission more or fewer from run to run (8 or 9
    # on a command line that is 6 once the session is known, measured
    # 2026-12-15 under load): the lines compared are the operations', so
    # each server has run one of each write before they are.
    for c in both.values():
        c.yieldwarm.c.update_one({}, {"$set": {"z": 1}}, upsert=True)
        c.yieldwarm.c.delete_one({})
        c.drop_database("yieldwarm")
    yield both
    for name, c in both.items():
        c.admin.command("setParameter", 1, **{_PARAMETER: -1, _PERIOD: was[name]})


def _set(servers: dict[str, Any], iterations: int) -> None:
    for c in servers.values():
        c.admin.command("setParameter", 1, **{_PARAMETER: iterations})


def _answer(client: Any, command: dict) -> dict:
    try:
        reply = client.admin.command(command)
    except Exception as e:  # noqa: BLE001 - the refusal is the answer
        details = getattr(e, "details", None) or {}
        return {"code": details.get("code"), "errmsg": details.get("errmsg")}
    return {k: v for k, v in reply.items() if k in ("was", _PARAMETER, _PERIOD)}


def test_the_parameter_is_mongods(servers: dict[str, Any]) -> None:
    """An int of any sign, a fraction truncated, a bool a one, and the
    refusals of what is not an int or does not fit one."""
    for value in [100, 0, -1, -5, 2**31 - 1, 2**31, 3.5, 3.0, "7", True, None, [1]]:
        _set(servers, -1)
        answers = {
            name: [
                _answer(c, {"setParameter": 1, _PARAMETER: value}),
                _answer(c, {"getParameter": 1, _PARAMETER: 1}),
            ]
            for name, c in servers.items()
        }
        same(answers["rust"], answers["mongod"])


def test_the_parameter_is_listed_with_its_default(servers: dict[str, Any]) -> None:
    _set(servers, -1)
    got = {
        name: c.admin.command("getParameter", {"showDetails": True}, **{_PARAMETER: 1})[_PARAMETER]
        for name, c in servers.items()
    }
    same(got["rust"], got["mongod"])
    assert got["rust"]["value"] == -1


_SIZES = (0, 1, 3, 4, 5, 8, 9, 10, 11, 19, 20, 21, 30)


def _seed(db: Any, n: int, index: bool) -> None:
    if n:
        db.c.insert_many([{"_id": i, "x": i, "y": i % 3} for i in range(n)])
    else:
        db.create_collection("c")
    if index:
        db.c.create_index("x")


#: What one yield-counting comparison runs: `(name, operation, index)`. Each
#: is a plan executor whose `work()` calls are the ones its root stage
#: counts: a scan's documents and one more for its end, a SORT's twice that,
#: a limit's results, a write of one's first match.
_SHAPES: list[tuple[str, Callable[[Any], Any], bool]] = [
    ("find", lambda db: list(db.c.find({}, batch_size=5000)), False),
    ("find_ixscan", lambda db: list(db.c.find({"x": {"$gte": 0}}, batch_size=5000)), True),
    ("find_filter", lambda db: list(db.c.find({"y": 1}, batch_size=5000)), False),
    ("find_sort", lambda db: list(db.c.find({}, batch_size=5000).sort("y", 1)), False),
    ("find_limit", lambda db: list(db.c.find({}).limit(3)), False),
    ("update_many", lambda db: db.c.update_many({}, {"$set": {"z": 1}}), False),
    ("update_many_ix", lambda db: db.c.update_many({"x": {"$gte": 0}}, {"$set": {"z": 1}}), True),
    ("update_many_nomatch", lambda db: db.c.update_many({"y": 9}, {"$set": {"z": 1}}), False),
    ("update_one", lambda db: db.c.update_one({}, {"$set": {"z": 1}}), False),
    ("delete_many", lambda db: db.c.delete_many({}), False),
    ("delete_one", lambda db: db.c.delete_one({}), False),
    (
        "find_one_and_update",
        lambda db: db.c.find_one_and_update({"y": 1}, {"$set": {"z": 1}}),
        False,
    ),
    ("count", lambda db: db.command("count", "c", query={"y": 1}), False),
    ("distinct", lambda db: db.c.distinct("y"), False),
    ("aggregate_match", lambda db: list(db.c.aggregate([{"$match": {"y": 1}}])), False),
]


def _yields(client: Any, is_mongod: bool, n: int, op: Callable[[Any], Any], index: bool) -> list:
    lines, entries = logged(
        client, is_mongod, lambda db: _seed(db, n, index), op, prefix="yielditers"
    )
    return [
        (attr.get("type"), attr.get("numYields"), attr.get("queues", {}).get("execution"))
        for _, attr in lines
    ] + [e.get("numYield") for e in entries]


@pytest.mark.parametrize(("name", "op", "index"), _SHAPES, ids=[s[0] for s in _SHAPES])
def test_each_work_unit_of_a_plan_counts_toward_a_yield(
    servers: dict[str, Any], name: str, op: Callable[[Any], Any], index: bool
) -> None:
    """With 10 iterations the plan yields once per ten `work()` calls: the
    yields of an operation of each size are mongod's, the line and the
    profile entry both."""
    _set(servers, 10)
    for n in _SIZES:
        got = {
            "rust": _yields(servers["rust"], False, n, op, index),
            "mongod": _yields(servers["mongod"], True, n, op, index),
        }
        same({"n": n, "answer": got["rust"]}, {"n": n, "answer": got["mongod"]})


def _lines(client: Any, is_mongod: bool, op: Callable[[Any], Any]) -> list[dict]:
    lines, _ = logged(
        client,
        is_mongod,
        lambda db: db.c.insert_many([{"_id": i, "x": i} for i in range(1000)]),
        op,
        prefix="yieldlines",
    )
    shown = ("type", "numYields", "locks", "flowControl", "queues")
    return [
        {
            k: (
                {n: v for n, v in a[k].items() if n in ("ingress", "execution")}
                if k == "queues"
                else a[k]
            )
            for k in shown
            if k in a
        }
        for _, a in lines
    ]


@pytest.mark.parametrize(
    ("name", "op"),
    [
        ("update_many", lambda db: db.c.update_many({}, {"$set": {"z": 1}})),
        ("delete_many", lambda db: db.c.delete_many({})),
        ("find", lambda db: list(db.c.find({}, batch_size=2000))),
        ("find_in_batches", lambda db: list(db.c.find({}))),
    ],
    ids=["update_many", "delete_many", "find", "find_in_batches"],
)
def test_a_yield_takes_its_locks_and_tickets_again(
    servers: dict[str, Any], name: str, op: Callable[[Any], Any]
) -> None:
    """A 1,000-document operation at 100 iterations yields ten times, and
    takes its locks, its flow control ticket and its execution ticket
    eleven times: 12 execution admissions beside the 2 of one that did not
    yield. A cursor's batches count their own works: a `getMore` starts the
    tracker again."""
    _set(servers, 100)
    same(_lines(servers["rust"], False, op), _lines(servers["mongod"], True, op))


def test_batches_below_the_iterations_never_yield(servers: dict[str, Any]) -> None:
    """Each `getMore` starts the executor's tracker again: batches of sixty
    over 250 documents, 250 works in all, yield on neither server."""
    _set(servers, 100)

    def op(db: Any) -> None:
        list(db.c.find({}, batch_size=60))

    same(_lines(servers["rust"], False, op), _lines(servers["mongod"], True, op))
