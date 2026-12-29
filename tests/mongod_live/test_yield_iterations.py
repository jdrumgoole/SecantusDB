"""`internalQueryExecYieldIterations` against a live mongod 8.2 (RM-355).

mongod's `PlanYieldPolicy` asks its `ElapsedTracker` whether to yield before
each `work()` call of a plan executor. With the iterations parameter set the
tracker says yes every that-many calls, whatever the clock says, and each
yield returns the operation's locks, its flow control ticket and its
execution ticket, and takes them again. Each test runs the same thing on
both servers and compares the answers, with the period set out of reach so
that only the iterations yield.

A pipeline mongod runs in its slot-based engine (SBE) pings the tracker from
its stages, not from the executor (`plan_executor_sbe.cpp` pings none):
`PlanStage::checkForInterruptAndYield` at the top of each `getNext` of a
`ScanStage`, an index scan, a sort's output and a `HashAggStage`. A `$group`
of three groups over `n` documents pings `n + 1` (the scan, once for each
document and for its end) plus `3 + 1` (the groups and the end): `n + 5`. The
`_SBE_*` tests below compare what each such shape yields at one iteration,
where `numYields` is the pings; a shape this server does not model prints no
`numYields`, which the second list pins.

A `$lookup` mongod joins in that engine is pinged the same way
(`_JOIN_SHAPES` below): by hash, through an index (an `ixseek` for each
interval and its end, a `seek` for each record, the group of each local
row), by a nested loop (the foreign `scan` for each local row and its end,
the group), or by the dynamic join that does either for a row. One mongod
runs in the classic engine (a `$lookup` with a sub-pipeline, or one that
absorbs an `$unwind`) runs a query of its own for each local row under the
plan cache, whose trial period and replay ping as `MultiPlanStage` and
`CachedPlanStage` do.

Left out, and in `tasks/backlog-rust-mongodb.md` under RM-355: a `$sort`
behind 32 or more groups, and a sub-pipeline's query left part-way between
two batches or stopped short of its end by a limit at more than one
iteration.
"""

from __future__ import annotations

import json
import os
import time
import warnings
from collections.abc import Callable, Iterator
from typing import Any

import pytest
from pymongo import WriteConcern

from tests.backlog import opdebug

from .conftest import same

_PARAMETER = "internalQueryExecYieldIterations"
_PERIOD = "internalQueryExecYieldPeriodMS"
_NEVER = 86_400_000


def logged(client: Any, is_mongod: bool, *args: Any, **kwargs: Any) -> Any:
    """`opdebug.logged`, printing what a failure of a yield-count comparison
    needs (RM-10082, whose cause `KEEP_DROPPED_TABLES` in
    `tests/backlog/conftest.py` keeps away): each `Slow query` line of the
    operation whole (`writeConflicts`, `storage`, `durationMillis`), every
    other line mongod logged meanwhile (a background DDL moves the catalog
    under a lock-free reader's snapshot, which `SnapshotAttempt` counts as a
    yield), and the load. pytest shows it only for a test that fails."""
    t0 = time.time()
    before = client.admin.command("getLog", "global")["log"] if is_mongod else []
    result = opdebug.logged(client, is_mongod, *args, **kwargs)
    who = "mongod" if is_mongod else "rust"
    for comp, attr in result[0]:
        keep = {
            k: attr[k]
            for k in (
                "numYields",
                "numInterruptChecks",
                "writeConflicts",
                "durationMillis",
                "storage",
                "locks",
                "queues",
                "totalOplogSlotDurationMicros",
                "planningTimeMicros",
                "queryFramework",
            )
            if k in attr
        }
        print(f"RM-10082 {who} {comp} {_first_key(attr)} {json.dumps(keep, default=str)[:1200]}")
        if is_mongod and attr.get("writeConflicts"):
            # Not a failure: a passing run's warning summary names the draw.
            warnings.warn(f"RM-10082 mongod retried a write conflict: {keep}", stacklevel=2)
    if is_mongod:
        after = client.admin.command("getLog", "global")["log"]
        # The log is a ring: once it is full its first lines go as new ones
        # come, so the window starts after the last line seen before.
        last = before[-1] if before else None
        start = next((i + 1 for i in range(len(after) - 1, -1, -1) if after[i] == last), 0)
        window = after[start:]
        for raw in window:
            entry = json.loads(raw)
            attr = entry.get("attr") or {}
            ns = str(attr.get("ns", ""))
            if entry.get("msg") == "Slow query" and ".yieldopen_" in "." + ns:
                continue
            stamp = entry.get("t", {}).get("$date", "")
            print(
                f"RM-10082 mongod other {stamp} {entry.get('c')} {entry.get('msg')!r} "
                f"ns={ns!r} cmd={_first_key(attr)!r} ms={attr.get('durationMillis')}"
            )
    print(
        f"RM-10082 {who} elapsed={time.time() - t0:.3f}s loadavg={os.getloadavg()} "
        f"cpus={os.cpu_count()}"
    )
    return result


def _first_key(attr: dict) -> str:
    command = attr.get("command")
    return next(iter(command), "") if isinstance(command, dict) else ""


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
    ("find_id", lambda db: list(db.c.find({"_id": 1})), False),
    ("update_id", lambda db: db.c.update_one({"_id": 1}, {"$set": {"z": 1}}), False),
    ("delete_id", lambda db: db.c.delete_one({"_id": 1}), False),
    (
        "find_one_and_update_id",
        lambda db: db.c.find_one_and_update({"_id": 1}, {"$set": {"z": 1}}),
        False,
    ),
    ("aggregate_id", lambda db: list(db.c.aggregate([{"$match": {"_id": 1}}])), False),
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


@pytest.mark.parametrize("iterations", [1, 3, 10, 15, 30])
def test_a_find_and_modify_yield_takes_one_admission_as_an_updates_does(
    servers: dict[str, Any], iterations: int
) -> None:
    """A `findAndModify` that scans 30 documents for its match yields as an
    `update`'s plan does: its locks and its execution ticket go, and one
    admission takes them again, so two yields move a command of 3 admissions
    to 5 (measured on mongod 8.2.11, 2026-12-16). This server took two
    admissions for each (RM-355), and re-took the retryable write's session
    rows with the plan's locks."""
    _set(servers, iterations)

    def op(db: Any) -> None:
        db.c.find_one_and_update({"x": 29}, {"$set": {"z": 1}})

    got = {
        "rust": _yields(servers["rust"], False, 30, op, False),
        "mongod": _yields(servers["mongod"], True, 30, op, False),
    }
    same(got["rust"], got["mongod"])
    assert got["mongod"][0][2]["admissions"] == 3 + got["mongod"][0][1]


def _checks(client: Any, is_mongod: bool, n: int, op: Callable[[Any], Any]) -> list:
    """`(type, numInterruptChecks, numYields)` of each of `op`'s lines, the
    write acknowledged at `w: 1`. Under the default majority the line counts
    the waits of the write concern too, up to three checks that mongod makes
    only for a wait not over yet: held back until it was, a `findAndModify`
    counted 28 and not 31 (mongod 8.2.11, 2026-12-29; at `w: 1`, 24 both
    ways). `test_interrupt_checks.py` compares those waits."""
    lines, _ = logged(
        client,
        is_mongod,
        lambda db: _seed(db, n, False),
        lambda db: op(db.with_options(write_concern=WriteConcern(w=1))),
        prefix="yieldchecks",
    )
    return [(a.get("type"), a.get("numInterruptChecks"), a.get("numYields")) for _, a in lines]


@pytest.mark.parametrize("iterations", [0, 1, 2, 3])
@pytest.mark.parametrize(
    "name",
    ["update", "update_new", "delete", "update_id", "update_sorted"],
)
def test_a_retryable_find_and_modifys_image_write_pings_its_own_tracker(
    servers: dict[str, Any], iterations: int, name: str
) -> None:
    """A retryable `findAndModify` keeps its image with `writeToImageCollection`,
    an update plan of its own whose yield policy is `INTERRUPT_ONLY` and whose
    update stage answers EOF on its first `work()` (r8.2.11, `oplog.cpp`,
    `UpdateStage::doWork`): one ping of a fresh `ElapsedTracker`, which the
    iterations 0 and 1 hit and a check for interrupt answers, and nothing
    else. mongod counted one interrupt check more than this server did at
    one iteration, 177 and 176 for a match among 30 documents, at any yield
    count (measured 2026-12-15 and 2026-12-16), and the same at two or more
    iterations (RM-355)."""
    _set(servers, iterations)
    ops: dict[str, Callable[[Any], Any]] = {
        "update": lambda db: db.c.find_one_and_update({"x": 29}, {"$set": {"z": 1}}),
        "update_new": lambda db: db.c.find_one_and_update(
            {"x": 29}, {"$set": {"z": 1}}, return_document=True
        ),
        "delete": lambda db: db.c.find_one_and_delete({"x": 29}),
        "update_id": lambda db: db.c.find_one_and_update({"_id": 29}, {"$set": {"z": 1}}),
        "update_sorted": lambda db: db.c.find_one_and_update(
            {"x": {"$gte": 20}}, {"$set": {"z": 1}}, sort=[("x", -1)]
        ),
    }
    got = {
        "rust": _checks(servers["rust"], False, 30, ops[name]),
        "mongod": _checks(servers["mongod"], True, 30, ops[name]),
    }
    same(got["rust"], got["mongod"])


@pytest.mark.parametrize("iterations", [3, 10])
@pytest.mark.parametrize("n", [31, 33, 64, 96, 100, 150, 200])
def test_the_yield_tracker_starts_again_at_each_cursor_stage_load(
    servers: dict[str, Any], iterations: int, n: int
) -> None:
    """`[{$addFields}]` over 100 documents at 10 iterations yields 9 times on
    mongod 8.2.11, not 10: the cursor stage loads buffers of 32, 64 and 5
    results (3 + 6 + 0 yields), and each load ends in
    `releaseAllAcquiredResources`, a detach and a reattach, which starts the
    executor's `ElapsedTracker` again (`resetTimer`), so the pings a load
    leaves short of the iterations are lost (measured 2026-12-16). At 3
    iterations 32 yields, not 33. Without the restart this server counted the
    pings of the whole read."""
    _set(servers, iterations)
    op = _pipeline([{"$addFields": {"q": 1}}])
    got = {
        "rust": _yields(servers["rust"], False, n, op, False),
        "mongod": _yields(servers["mongod"], True, n, op, False),
    }
    same({"n": n, "answer": got["rust"]}, {"n": n, "answer": got["mongod"]})


def test_a_whole_read_behind_a_cursor_stage_prints_no_yields_past_one_buffer(
    servers: dict[str, Any],
) -> None:
    """A pipeline whose stage behind the plan blocks (`$sort`, `$group`,
    `$count`) pulls the whole result through the cursor stage's buffers, and
    mongod's tracker starts again at each: this server read it at once, so
    from 32 results on, with more than one iteration, it prints no
    `numYields` rather than the count of one continuous tracker (10 where
    mongod's is 9). One buffer is counted."""
    _set(servers, 10)
    for tail in ({"$sort": {"y": 1}}, {"$group": {"_id": "$y"}}, {"$count": "n"}):
        op = _pipeline([{"$addFields": {"q": 1}}, tail])
        for n in (20, 100):
            mongod = _yields(servers["mongod"], True, n, op, False)
            rust = _yields(servers["rust"], False, n, op, False)
            assert mongod[0][1] is not None, mongod
            if n < 32:
                assert rust[0][1] == mongod[0][1], (tail, n, rust, mongod)
            else:
                assert rust[0][1] is None and rust[-1] is None, (tail, n, rust)


def test_batches_below_the_iterations_never_yield(servers: dict[str, Any]) -> None:
    """Each `getMore` starts the executor's tracker again: batches of sixty
    over 250 documents, 250 works in all, yield on neither server."""
    _set(servers, 100)

    def op(db: Any) -> None:
        list(db.c.find({}, batch_size=60))

    same(_lines(servers["rust"], False, op), _lines(servers["mongod"], True, op))


def test_an_id_equality_never_yields(servers: dict[str, Any]) -> None:
    """mongod's express executor has no yield policy: an `_id` equality
    pings nothing, so it yields 0 times at one iteration, over any number of
    documents and whether or not one matches."""
    _set(servers, 1)
    shapes = {
        "find": lambda db: list(db.c.find({"_id": 1})),
        "update": lambda db: db.c.update_one({"_id": 1}, {"$set": {"z": 1}}),
        "delete": lambda db: db.c.delete_one({"_id": 1}),
        "aggregate": lambda db: list(db.c.aggregate([{"$match": {"_id": 1}}])),
        "aggregate_group": lambda db: list(
            db.c.aggregate([{"$match": {"_id": 2}}, {"$group": {"_id": "$y"}}])
        ),
    }
    for name, op in shapes.items():
        for n in (0, 1, 3):
            got = {
                "rust": _yields(servers["rust"], False, n, op, False),
                "mongod": _yields(servers["mongod"], True, n, op, False),
            }
            same(
                {"shape": name, "n": n, "got": got["rust"]},
                {"shape": name, "n": n, "got": got["mongod"]},
            )


_GROUP = {"$group": {"_id": "$y", "c": {"$sum": 1}}}

#: `(name, pipeline, index)`: pipelines mongod runs in SBE whose pings this
#: server counts as its stages do, so that `numYields` is the same at one
#: iteration, where it is the pings. Each reads its documents through a scan
#: (a call for each document and one for the end), an index scan (each key,
#: and each fetch under it a call: a `LimitSkipStage` of one over the
#: `ScanStage` that seeks), and a sort (each document out, and the end),
#: under a `HashAggStage` (each group out, and the end).
_SBE_SHAPES: list[tuple[str, list[dict], bool]] = [
    ("group", [_GROUP], False),
    ("group_one", [{"$group": {"_id": None, "n": {"$sum": 1}}}], False),
    ("count", [{"$group": {"_id": 1, "n": {"$sum": 1}}}], False),
    ("count_stage", [{"$match": {"y": {"$gte": 0}}}, {"$count": "n"}], False),
    ("match", [{"$match": {"y": 1}}, _GROUP], False),
    ("match_nothing", [{"$match": {"x": 999}}, {"$group": {"_id": None, "n": {"$sum": 1}}}], False),
    ("sort", [{"$sort": {"y": 1}}, {"$group": {"_id": "$y"}}], False),
    ("sort_limit", [{"$sort": {"y": 1}}, {"$limit": 3}, _GROUP], False),
    ("sort_index", [{"$sort": {"x": -1}}, {"$group": {"_id": "$y", "f": {"$first": "$x"}}}], True),
    ("sort_limit_index", [{"$sort": {"x": 1}}, {"$limit": 4}, {"$group": {"_id": "$y"}}], True),
    ("skip", [{"$skip": 2}, _GROUP], False),
    # The scan stops at the limit, calling no more: no call for its end.
    ("limit", [{"$limit": 3}, _GROUP], False),
    ("project", [{"$project": {"y": 1}}, _GROUP], False),
    ("sort_by_count", [{"$sortByCount": "$y"}], False),
    ("bucket", [{"$bucket": {"groupBy": "$x", "boundaries": [0, 5, 100]}}], False),
    ("group_group", [_GROUP, {"$group": {"_id": None, "t": {"$sum": "$c"}}}], False),
    ("group_project", [_GROUP, {"$project": {"c": 1}}], False),
    ("group_sort", [_GROUP, {"$sort": {"_id": 1}}], False),
    ("group_skip", [_GROUP, {"$skip": 1}], False),
    ("group_unwind", [{"$group": {"_id": "$y", "a": {"$push": "$x"}}}, {"$unwind": "$a"}], False),
    ("group_limit", [_GROUP, {"$limit": 2}], False),
    ("index_range", [{"$match": {"x": {"$gt": 2, "$lt": 9}}}, _GROUP], True),
    ("index_filter", [{"$match": {"x": {"$gte": 2}, "y": 1}}, _GROUP], True),
    ("index_project", [{"$match": {"x": {"$lt": 7}}}, {"$project": {"y": 1}}, _GROUP], True),
    ("index_covered", [{"$match": {"x": {"$gte": 0}}}, {"$group": {"_id": "$x"}}], True),
    (
        "index_count",
        [{"$match": {"x": {"$gte": 2}}}, {"$group": {"_id": 1, "n": {"$sum": 1}}}],
        True,
    ),
    (
        "index_point_count",
        [{"$match": {"x": 3}}, {"$group": {"_id": None, "n": {"$sum": 1}}}],
        True,
    ),
    ("index_sort", [{"$match": {"x": {"$gte": 0}}}, {"$sort": {"y": 1}}, _GROUP], True),
    ("two_groups_index", [{"$match": {"x": {"$lt": 8}}}, _GROUP, {"$group": {"_id": None}}], True),
    # A `$lookup` of the collection itself: a hash join, whose foreign side
    # is read when the first row is asked for.
    (
        "lookup",
        [{"$lookup": {"from": "c", "localField": "y", "foreignField": "y", "as": "j"}}],
        False,
    ),
]

#: Shapes mongod runs in SBE that this server does not model: a plan whose
#: pings are not known prints no `numYields` (on the line or the profile
#: entry) rather than a wrong figure. `(name, pipeline, index)`.
_SBE_UNMODELLED: list[tuple[str, list[dict], bool]] = [
    # An index scan of several intervals.
    ("index_in", [{"$match": {"x": {"$in": [1, 3, 5, 7]}}}, _GROUP], True),
    # A `$lookup` pushed down under a `$group`.
    (
        "group_lookup",
        [
            {"$group": {"_id": "$y"}},
            {"$lookup": {"from": "c", "localField": "_id", "foreignField": "y", "as": "j"}},
        ],
        False,
    ),
]


def _pipeline(pipeline: list[dict], **kw: Any) -> Callable[[Any], Any]:
    def op(db: Any) -> None:
        list(db.c.aggregate(pipeline, **kw))

    return op


@pytest.mark.parametrize(
    ("name", "pipeline", "index"), _SBE_SHAPES, ids=[s[0] for s in _SBE_SHAPES]
)
def test_a_slot_based_pipeline_pings_from_its_stages(
    servers: dict[str, Any], name: str, pipeline: list[dict], index: bool
) -> None:
    """At one iteration `numYields` is the pings: mongod's are the stages',
    not the executor's, and this server's are the same."""
    _set(servers, 1)
    for n in (0, 1, 3, 10):
        got = {
            "rust": _yields(servers["rust"], False, n, _pipeline(pipeline), index),
            "mongod": _yields(servers["mongod"], True, n, _pipeline(pipeline), index),
        }
        same({"n": n, "answer": got["rust"]}, {"n": n, "answer": got["mongod"]})


@pytest.mark.parametrize("iterations", [2, 3, 10])
def test_the_pings_of_a_slot_based_pipeline_yield_every_iterations(
    servers: dict[str, Any], iterations: int
) -> None:
    """The tracker starts again at each yield, so the yields are the pings
    over the iterations, the scan's and the groups' alike."""
    _set(servers, iterations)
    for n in (0, 5, 30, 100):
        op = _pipeline([_GROUP])
        got = {
            "rust": _yields(servers["rust"], False, n, op, False),
            "mongod": _yields(servers["mongod"], True, n, op, False),
        }
        same({"n": n, "answer": got["rust"]}, {"n": n, "answer": got["mongod"]})


@pytest.mark.parametrize(
    ("name", "pipeline", "index"), _SBE_UNMODELLED, ids=[s[0] for s in _SBE_UNMODELLED]
)
def test_a_slot_based_pipeline_this_server_cannot_count_prints_no_yields(
    servers: dict[str, Any], name: str, pipeline: list[dict], index: bool
) -> None:
    """mongod prints its count; this server, which does not model the
    pipeline's pings, prints none (the line's and the entry's), not a figure
    that is wrong."""
    _set(servers, 1)
    for n in (3, 10):
        mongod = _yields(servers["mongod"], True, n, _pipeline(pipeline), index)
        rust = _yields(servers["rust"], False, n, _pipeline(pipeline), index)
        assert mongod[0][1] is not None, mongod
        assert rust[0][1] is None, rust
        assert rust[-1] is None, rust


def _open_lines(
    client: Any, is_mongod: bool, n: int, op: Callable[[Any], Any], index: bool, checks: bool
) -> list:
    """Each operation's line: `(command or getMore, numYields,
    numInterruptChecks, nreturned)`, and the profile entries' yields."""
    lines, entries = logged(
        client, is_mongod, lambda db: _seed(db, n, index), op, prefix="yieldopen"
    )
    return [
        (
            "getMore" if "getMore" in (a.get("command") or {}) else "command",
            a.get("numYields"),
            a.get("numInterruptChecks") if checks else None,
            a.get("nreturned"),
        )
        for _, a in lines
    ] + [e.get("numYield") for e in entries]


#: `(name, pipeline, batchSize, index)`: pipelines mongod runs in SBE whose
#: cursor the first batch leaves open, so that its pings fall in the
#: `getMore`s: each pulls the groups its batch holds and, when it finds the
#: end, one ping more, over a tracker that goes on from the batch before.
_OPEN_SBE_SHAPES: list[tuple[str, list[dict], int, bool]] = [
    ("bucket", [{"$bucket": {"groupBy": "$x", "boundaries": [0, 4, 100]}}], 1, False),
    ("group_x", [{"$group": {"_id": "$x"}}], 2, False),
    ("group_y_one", [_GROUP], 1, False),
    ("group_x_three", [{"$group": {"_id": "$x"}}], 3, False),
    ("group_x_wide", [{"$group": {"_id": "$x"}}], 7, False),
    ("group_x_exact", [{"$group": {"_id": "$x"}}], 10, False),
    ("match", [{"$match": {"x": {"$gte": 3}}}, {"$group": {"_id": "$x"}}], 2, False),
    ("project", [{"$group": {"_id": "$x"}}, {"$project": {"_id": 1}}], 3, False),
    ("two_groups", [{"$group": {"_id": "$x"}}, {"$group": {"_id": "$_id"}}], 4, False),
    ("sort_by_count", [{"$sortByCount": "$x"}], 3, False),
    # mongod runs it in the classic engine, whose lines this server does not
    # print checks for: the yields are compared.
    ("index_range", [{"$match": {"x": {"$gt": 2}}}, {"$group": {"_id": "$x"}}], 2, True),
    ("batch_zero", [{"$group": {"_id": "$x"}}], 0, False),
]


@pytest.mark.parametrize("iterations", [-1, 0, 1, 2, 3, 4, 7, 10, 30])
@pytest.mark.parametrize(
    ("name", "pipeline", "batch", "index"),
    _OPEN_SBE_SHAPES,
    ids=[s[0] for s in _OPEN_SBE_SHAPES],
)
def test_a_cursor_left_open_over_a_slot_based_pipeline_pings_in_each_get_more(
    servers: dict[str, Any],
    iterations: int,
    name: str,
    pipeline: list[dict],
    batch: int,
    index: bool,
) -> None:
    """The pings of a batch that did not take the whole result fall in the
    `getMore`s: each pulls the groups its batch holds and one ping more for
    the end it finds, and the tracker goes on from the batch before (ten
    groups in batches of two at three iterations yield 4, 1, 0, 1, 1 and 0
    times; measured 8.2.11, 2026-12-16). Each line's yields and interrupt
    checks are mongod's."""
    _set(servers, iterations)
    op = _pipeline(pipeline, batchSize=batch)
    got = {
        "rust": _open_lines(servers["rust"], False, 10, op, index, name != "index_range"),
        "mongod": _open_lines(servers["mongod"], True, 10, op, index, name != "index_range"),
    }
    assert len(got["mongod"]) > 3, got
    same(got["rust"], got["mongod"])


@pytest.mark.parametrize("iterations", [1, 3, 10])
@pytest.mark.parametrize("batch", [1, 2, 5, 40, 101])
def test_a_cursor_left_open_over_a_sub_pipeline_pings_as_each_part_is_asked_for(
    servers: dict[str, Any], iterations: int, batch: int
) -> None:
    """A `$lookup` whose sub-pipeline an `$unwind` takes in, left open
    between batches: the executor's trial runs when it is made, a load of the
    cursor stage when its buffer is spent, and the plan's end when the stage
    asks past the last result (a load that came back exactly full has not
    found it, and asks again, with a global lock of its own). Each is pinged
    in the batch that asks for it, over a tracker of its own, so each line's
    yields and interrupt checks are mongod's, over foreign sides of 2 to
    100 results a row (RM-355; this server declined every such line)."""
    _set(servers, iterations)
    spec = [_correlated([]), {"$unwind": "$j"}]
    for local, foreign in ((3, 6), (12, 12), (4, 50), (2, 96), (2, 105), (3, 300)):
        mongod = _joined_lines(servers["mongod"], True, local, foreign, spec, batchSize=batch)
        rust = _joined_lines(servers["rust"], False, local, foreign, spec, batchSize=batch)
        assert all(m[1] is not None for m in mongod if isinstance(m, tuple)), mongod
        same(
            {"local": local, "foreign": foreign, "answer": rust},
            {"local": local, "foreign": foreign, "answer": mongod},
        )


@pytest.mark.parametrize("iterations", [1, 3])
@pytest.mark.parametrize(("limit", "batch"), [(200, 101), (70, 5), (150, 40), (1000, 7)])
def test_a_cursor_left_open_by_a_limit_in_a_sub_pipeline_counts_the_loads_it_asked_for(
    servers: dict[str, Any], iterations: int, limit: int, batch: int
) -> None:
    """The `$limit` stops the cursor part-way through a row's sub-pipeline,
    in a later batch: the loads it asked for before were pinged then, and
    none after (a row of 134 results asked for 16 of them has had one load)."""
    _set(servers, iterations)
    spec = [_correlated([]), {"$unwind": "$j"}, {"$limit": limit}]
    for local, foreign in ((2, 99), (4, 300), (3, 400), (5, 500)):
        mongod = _joined_lines(servers["mongod"], True, local, foreign, spec, batchSize=batch)
        rust = _joined_lines(servers["rust"], False, local, foreign, spec, batchSize=batch)
        same(
            {"local": local, "foreign": foreign, "answer": rust},
            {"local": local, "foreign": foreign, "answer": mongod},
        )


def test_yields_print_with_no_iterations_set_whatever_the_pipeline(
    servers: dict[str, Any],
) -> None:
    """Only a count of pings goes unmodelled: by default `numYields` is
    time's, and printed for every pipeline."""
    _set(servers, -1)
    for pipeline in (
        [_GROUP],
        [{"$lookup": {"from": "c", "localField": "y", "foreignField": "y", "as": "j"}}],
    ):
        for c, is_mongod in ((servers["rust"], False), (servers["mongod"], True)):
            lines = _yields(c, is_mongod, 5, _pipeline(pipeline), False)
            assert lines[0][1] == 0, lines
            assert lines[-1] == 0, lines


@pytest.mark.parametrize("iterations", [3, 10])
@pytest.mark.parametrize(
    ("name", "pipeline"),
    [
        ("addfields", [{"$addFields": {"q": 1}}]),
        ("match_addfields", [{"$match": {"y": 1}}, {"$addFields": {"q": 1}}]),
    ],
)
def test_a_yield_inside_the_cursor_stage_takes_a_second_admission(
    servers: dict[str, Any], iterations: int, name: str, pipeline: list[dict]
) -> None:
    """The cursor stage takes the global IS and an execution ticket for each
    buffer it loads, and a yield of the plan it reads returns that ticket and
    takes another: one admission more for each yield, in the command that
    loads the buffer and in each `getMore` that loads another. Batches of
    five over 40 and 100 documents load buffers of 32, then 64, so that the
    first command, a `getMore` in the middle and the last each yield."""
    _set(servers, iterations)
    for n in (40, 100):
        op = _pipeline(pipeline, batchSize=5)
        got = {
            "rust": _yields(servers["rust"], False, n, op, False),
            "mongod": _yields(servers["mongod"], True, n, op, False),
        }
        same({"n": n, "answer": got["rust"]}, {"n": n, "answer": got["mongod"]})


def test_groups_read_through_a_cursor_stage_load_in_buffers(servers: dict[str, Any]) -> None:
    """Behind the pushed stages a cursor stage loads buffers of 32 results,
    and one tracker counts the pings of every load (measured 8.2.11,
    2026-12-16: 2g + 2 pings, so as many yields whatever the buffers). With
    no stage behind them there is no cursor stage and the groups ping as the
    batch pulls them, whatever their number."""
    for iterations in (1, 3):
        _set(servers, iterations)
        for n in (5, 31, 100):
            for tail in ([], [{"$addFields": {"q": 1}}]):
                op = _pipeline([{"$group": {"_id": "$x", "c": {"$sum": 1}}}, *tail])
                rust = _yields(servers["rust"], False, n, op, False)
                mongod = _yields(servers["mongod"], True, n, op, False)
                same(
                    {"i": iterations, "n": n, "tail": bool(tail), "answer": rust},
                    {"i": iterations, "n": n, "tail": bool(tail), "answer": mongod},
                )


_KEYED = [{"$group": {"_id": "$x", "a": {"$push": "$y"}}}]

#: `(name, pipeline, index)`: a cursor stage between a group and the client.
_GROUP_LOADS: list[tuple[str, list[dict], bool]] = [
    ("group_unwind", [*_KEYED, {"$unwind": "$a"}], False),
    ("group_match", [_GROUP, {"$match": {"c": {"$gt": 0}}}], False),
    ("group_match_nothing", [_GROUP, {"$match": {"c": {"$gt": 99}}}], False),
    ("group_redact", [{"$group": {"_id": "$x"}}, {"$redact": "$$KEEP"}], False),
    ("group_unwind_limit", [*_KEYED, {"$unwind": "$a"}, {"$limit": 2}], False),
    ("group_match_limit", [_GROUP, {"$match": {"c": {"$gt": 0}}}, {"$limit": 3}], False),
    ("group_unwind_addfields", [*_KEYED, {"$unwind": "$a"}, {"$addFields": {"q": 1}}], False),
    ("group_addfields_unwind", [*_KEYED, {"$addFields": {"q": 1}}, {"$unwind": "$a"}], False),
    ("covered_group", [{"$match": {"x": {"$gte": 0}}}, {"$group": {"_id": "$x"}}], True),
    ("covered_group_lt", [{"$match": {"x": {"$lt": 4}}}, {"$group": {"_id": "$x"}}], True),
    (
        "covered_group_addfields",
        [{"$match": {"x": {"$gte": 0}}}, {"$group": {"_id": "$x"}}, {"$addFields": {"q": 1}}],
        True,
    ),
    (
        "covered_group_first",
        [{"$match": {"x": {"$gte": 0}}}, {"$group": {"_id": "$x", "f": {"$first": "$x"}}}],
        True,
    ),
    ("covered_group_sorted", [{"$sort": {"x": 1}}, {"$group": {"_id": "$x"}}], True),
    ("covered_group_unfiltered", [{"$group": {"_id": "$x"}}], True),
]


@pytest.mark.parametrize(
    ("name", "pipeline", "index"), _GROUP_LOADS, ids=[s[0] for s in _GROUP_LOADS]
)
def test_a_group_read_through_the_cursor_stage_takes_an_admission_for_each_buffer(
    servers: dict[str, Any], name: str, pipeline: list[dict], index: bool
) -> None:
    """A classic stage behind a slot-based `$group`, and a `$group` answered
    from a DISTINCT_SCAN (a classic read), read the groups through the cursor
    stage: one global lock and one execution admission for each buffer of 32
    groups, then twice as many (measured 8.2.11, 2026-12-16: 3, 4 and 5
    admissions over 5, 40 and 100 groups, where this server took 2). Its
    interrupt checks are not compared: this server prints none for these."""
    _set(servers, -1)
    for n in (0, 5, 40, 100):
        got = {
            "rust": _yields(servers["rust"], False, n, _pipeline(pipeline), index),
            "mongod": _yields(servers["mongod"], True, n, _pipeline(pipeline), index),
        }
        same({"n": n, "answer": got["rust"]}, {"n": n, "answer": got["mongod"]})


@pytest.mark.parametrize("iterations", [0, 1, 2, 3])
@pytest.mark.parametrize(
    "name",
    [
        "fam_existing",
        "fam_insert",
        "fam_new_existing",
        "fam_new_insert",
        "update_existing",
        "update_insert",
        "fam_projection",
        "fam_delete_projection",
        "fam_in_one",
        "update_in_one",
    ],
)
def test_an_id_upsert_pings_the_yield_policy_the_express_path_has_not(
    servers: dict[str, Any], iterations: int, name: str
) -> None:
    """An `_id` equality with `upsert: true` is no express write: mongod
    plans it as `UPDATE` over `IDHACK`, whose executor has a yield policy,
    so one iteration yields once, over a document that is there or an insert
    (22 checks and one yield, 27 and one, against 17 and none for a plain
    `_id` update; measured 2026-12-15 and 2026-12-16, RM-355)."""
    _set(servers, iterations)
    ops: dict[str, Callable[[Any], Any]] = {
        "fam_existing": lambda db: db.c.find_one_and_update(
            {"_id": 26}, {"$set": {"z": 1}}, upsert=True
        ),
        "fam_insert": lambda db: db.c.find_one_and_update(
            {"_id": 99}, {"$set": {"z": 1}}, upsert=True
        ),
        "fam_new_existing": lambda db: db.c.find_one_and_update(
            {"_id": 26}, {"$set": {"z": 1}}, upsert=True, return_document=True
        ),
        "fam_new_insert": lambda db: db.c.find_one_and_update(
            {"_id": 99}, {"$set": {"z": 1}}, upsert=True, return_document=True
        ),
        "update_existing": lambda db: db.c.update_one({"_id": 26}, {"$set": {"z": 1}}, upsert=True),
        "update_insert": lambda db: db.c.update_one({"_id": 99}, {"$set": {"z": 1}}, upsert=True),
        "fam_projection": lambda db: db.c.find_one_and_update(
            {"_id": 26}, {"$set": {"z": 1}}, projection={"x": 1}
        ),
        "fam_delete_projection": lambda db: db.c.find_one_and_delete(
            {"_id": 26}, projection={"x": 1}
        ),
        "fam_in_one": lambda db: db.c.find_one_and_update(
            {"_id": {"$in": [26]}}, {"$set": {"z": 1}}
        ),
        "update_in_one": lambda db: db.c.update_one({"_id": {"$in": [26]}}, {"$set": {"z": 1}}),
    }
    got = {
        "rust": _checks(servers["rust"], False, 30, ops[name]),
        "mongod": _checks(servers["mongod"], True, 30, ops[name]),
    }
    same(got["rust"], got["mongod"])


_GROUP_X = {"$group": {"_id": "$x", "c": {"$sum": 1}}}

#: `(name, pipeline)`: classic stages that pull, drop or stop behind a `$group`
#: of more than one buffer of 32 groups.
_READING_TAILS: list[tuple[str, list[dict]]] = [
    ("addfields", [{"$group": {"_id": "$x"}}, {"$addFields": {"q": 1}}]),
    ("unwind", [*_KEYED, {"$unwind": "$a"}]),
    ("match", [_GROUP_X, {"$match": {"c": {"$gt": 0}}}]),
    ("match_some", [_GROUP_X, {"$match": {"_id": {"$lt": 2}}}]),
    ("redact", [{"$group": {"_id": "$x"}}, {"$redact": "$$KEEP"}]),
    ("limit", [{"$group": {"_id": "$x"}}, {"$limit": 50}]),
    ("limit_few", [{"$group": {"_id": "$x"}}, {"$limit": 5}]),
    ("limit_more", [{"$group": {"_id": "$x"}}, {"$limit": 500}]),
    ("skip", [{"$group": {"_id": "$x"}}, {"$skip": 40}]),
    ("unwind_limit", [*_KEYED, {"$unwind": "$a"}, {"$limit": 70}]),
    ("match_limit", [_GROUP_X, {"$match": {"c": {"$gt": 0}}}, {"$limit": 70}]),
    ("unwind_addfields", [*_KEYED, {"$unwind": "$a"}, {"$addFields": {"q": 1}}]),
]


@pytest.mark.parametrize("iterations", [-1, 1, 3])
@pytest.mark.parametrize("batch", [0, 10, 7, 1000])
@pytest.mark.parametrize(("name", "pipeline"), _READING_TAILS, ids=[s[0] for s in _READING_TAILS])
def test_a_cursor_over_more_than_one_buffer_of_groups_and_a_reading_tail_counts_its_pings(
    servers: dict[str, Any], iterations: int, batch: int, name: str, pipeline: list[dict]
) -> None:
    """A `$unwind`, `$match`, `$redact`, `$skip` or `$limit` behind a `$group`
    of 100 groups loads the cursor stage's buffers of 32, 64, ... groups as
    it pulls: each load pings the slot-based group once for each group it
    takes and once for the end, over one tracker that goes on between loads
    and operations (measured 8.2.11, 2026-12-16: 133, 0, 0, 64, ... yields
    in batches of ten at one iteration). A load a `$limit` never asks for
    pings nothing. A `batchSize: 0` command prints the planner's 5 interrupt
    checks and its `getMore`, which takes no lock of its own, one fewer than
    the whole run counts (measured 8.2.11, 2026-12-16 and 2026-12-17: 5 and 7
    for `[{$group}, {$addFields}]` of 100 groups, 8 whole)."""
    _set(servers, iterations)
    op = _pipeline(pipeline, batchSize=batch)
    got = {
        "rust": _open_lines(servers["rust"], False, 100, op, False, True),
        "mongod": _open_lines(servers["mongod"], True, 100, op, False, True),
    }
    assert any(y is not None for y in got["mongod"]), got
    same(
        {"i": iterations, "b": batch, "answer": got["rust"]},
        {"i": iterations, "b": batch, "answer": got["mongod"]},
    )


def _lookup_spec(local: str = "y", foreign: str = "y", frm: str = "d") -> dict:
    return {"$lookup": {"from": frm, "localField": local, "foreignField": foreign, "as": "j"}}


def _joined_lines(
    client: Any,
    is_mongod: bool,
    local: int,
    foreign: int,
    pipeline: list[dict],
    index: str | None = None,
    **kw: Any,
) -> list:
    """Each operation's `(command or getMore, numYields, numInterruptChecks,
    nreturned)` for an `aggregate` over `c` of `local` documents that joins
    `d` of `foreign` (indexed on `index`), and the profile entries' yields."""

    def setup(db: Any) -> None:
        for name, n in (("c", local), ("d", foreign)):
            if n:
                db[name].insert_many([{"_id": i, "x": i, "y": i % 3} for i in range(n)])
            else:
                db.create_collection(name)
        if index:
            db.d.create_index(index)

    def op(db: Any) -> None:
        list(db.c.aggregate(pipeline, **kw))

    lines, entries = logged(client, is_mongod, setup, op, prefix="yieldjoin")
    return [
        (
            "getMore" if "getMore" in (a.get("command") or {}) else "command",
            a.get("numYields"),
            a.get("numInterruptChecks"),
            a.get("nreturned"),
        )
        for _, a in lines
    ] + [e.get("numYield") for e in entries]


#: `(name, pipeline)`: pipelines whose joins mongod runs by hash, whose
#: foreign side `HashLookupStage::open` reads whole when the first row is
#: asked for: `ScanStage::getNext` of the foreign collection pings once for
#: each record and its end, and the `HashAggStage` of each record's key set
#: once for its one group and once for its end, so the join's own pings are
#: `3 * foreign + 1` (r8.2.11, `hash_lookup.cpp`, `gen_lookup.cpp`; the
#: `coscan` and `unwind` stages of the key program hold no yield policy);
#: those of the local rows are the find layer's, as for a `$group`.
_JOIN_SHAPES: list[tuple[str, list[dict]]] = [
    ("lookup", [_lookup_spec()]),
    ("lookup_on_x", [_lookup_spec("x", "x")]),
    ("match_lookup", [{"$match": {"x": {"$gte": 1}}}, _lookup_spec()]),
    ("lookup_match", [_lookup_spec(), {"$match": {"x": {"$gte": 1}}}]),
    ("sort_lookup", [{"$sort": {"y": 1}}, _lookup_spec()]),
    ("sort_limit_lookup", [{"$sort": {"y": 1}}, {"$limit": 3}, _lookup_spec()]),
    ("limit_lookup", [{"$limit": 2}, _lookup_spec()]),
    ("skip_limit_lookup", [{"$skip": 1}, {"$limit": 2}, _lookup_spec()]),
    ("two_lookups", [_lookup_spec(), _lookup_spec("y", "x")]),
    ("missing_collection", [_lookup_spec(frm="nothere")]),
]


@pytest.mark.parametrize("iterations", [1, 2, 10])
@pytest.mark.parametrize(("name", "pipeline"), _JOIN_SHAPES, ids=[s[0] for s in _JOIN_SHAPES])
def test_a_hash_join_pings_the_yield_policy_as_its_stages_do(
    servers: dict[str, Any], iterations: int, name: str, pipeline: list[dict]
) -> None:
    """The first batch takes the whole result: the join's foreign side and
    the local rows' pings are mongod's, over every foreign size and local
    size, the line's yields and interrupt checks and the profile entry's."""
    _set(servers, iterations)
    for local, foreign in ((4, 6), (0, 3), (5, 0), (12, 12)):
        got = {
            "rust": _joined_lines(servers["rust"], False, local, foreign, pipeline),
            "mongod": _joined_lines(servers["mongod"], True, local, foreign, pipeline),
        }
        same(
            {"local": local, "foreign": foreign, "answer": got["rust"]},
            {"local": local, "foreign": foreign, "answer": got["mongod"]},
        )


@pytest.mark.parametrize("iterations", [1, 3])
@pytest.mark.parametrize("batch", [0, 1, 2, 3, 5])
@pytest.mark.parametrize(
    "name",
    ["lookup", "match_lookup", "sort_lookup", "limit_lookup", "two_lookups"],
)
def test_a_cursor_left_open_over_a_hash_join_reads_the_foreign_side_with_its_first_row(
    servers: dict[str, Any], iterations: int, batch: int, name: str
) -> None:
    """A `batchSize: 0` command asks for no row and pings nothing (its
    interrupt checks are its planner's); the first batch that does ask reads
    the foreign side whole, and each row and the end pings on, over a
    tracker that goes on from the batch before. Each line's yields and
    checks are mongod's."""
    pipeline = dict(_JOIN_SHAPES)[name]
    _set(servers, iterations)
    got = {
        "rust": _joined_lines(servers["rust"], False, 5, 4, pipeline, batchSize=batch),
        "mongod": _joined_lines(servers["mongod"], True, 5, 4, pipeline, batchSize=batch),
    }
    same(got["rust"], got["mongod"])


def _compare_joins(
    servers: dict[str, Any],
    pipeline: list[dict],
    shapes: tuple[tuple[int, int], ...],
    index: str | None = None,
    **kw: Any,
) -> None:
    for local, foreign in shapes:
        got = {
            "rust": _joined_lines(servers["rust"], False, local, foreign, pipeline, index, **kw),
            "mongod": _joined_lines(servers["mongod"], True, local, foreign, pipeline, index, **kw),
        }
        assert any(isinstance(m, tuple) and m[1] is not None for m in got["mongod"]), got
        same(
            {"local": local, "foreign": foreign, "answer": got["rust"]},
            {"local": local, "foreign": foreign, "answer": got["mongod"]},
        )


@pytest.mark.parametrize("iterations", [1, 3])
@pytest.mark.parametrize("index", ["y", "x"])
@pytest.mark.parametrize("batch", [None, 0, 2])
def test_an_indexed_loop_join_pings_the_yield_policy_as_its_stages_do(
    servers: dict[str, Any], iterations: int, index: str, batch: int | None
) -> None:
    """An index that leads with the foreign field makes the join an indexed
    loop join, which pings for each local row it is asked for: its `ixseek`
    once for each entry of an interval and for the interval's end, its `seek`
    (under a `limit 1`) once for each record, and the `HashAggStage` that
    groups the matches once, the `limit 1` over the union stopping it there
    (r8.2.11, `buildIndexJoinLookupStage`). Over 4 local rows and 6 foreign
    that is 24 pings beside the find layer's 5 (29, and 33 by the plan's
    `opens` and `eof` counts, which count the ends of runs a limit cut)."""
    _set(servers, iterations)
    kw = {} if batch is None else {"batchSize": batch}
    spec = [_lookup_spec(index, index)]
    _compare_joins(servers, spec, ((4, 6), (3, 0), (12, 12)), index, **kw)


@pytest.mark.parametrize("iterations", [1, 3])
@pytest.mark.parametrize("batch", [None, 0, 2])
@pytest.mark.parametrize(
    "name", ["lookup", "match_lookup", "sort_limit_lookup", "limit_lookup", "two_lookups"]
)
def test_a_nested_loop_join_pings_the_yield_policy_as_its_stages_do(
    servers: dict[str, Any], iterations: int, batch: int | None, name: str
) -> None:
    """With no disk allowed a collection with no index to seek is joined by a
    nested loop: for each local row the foreign `scan` is pulled to its end by
    the `HashAggStage` that groups the matches, which is asked once
    (`buildNljLookupStage`), so `foreign + 2` pings for each row."""
    _set(servers, iterations)
    kw: dict[str, Any] = {"allowDiskUse": False}
    if batch is not None:
        kw["batchSize"] = batch
    _compare_joins(servers, dict(_JOIN_SHAPES)[name], ((4, 6), (3, 0), (12, 12)), **kw)


@pytest.mark.parametrize("iterations", [1, 3])
@pytest.mark.parametrize("batch", [None, 2])
def test_a_dynamic_indexed_loop_join_pings_for_each_branch_it_takes(
    servers: dict[str, Any], iterations: int, batch: int | None
) -> None:
    """A collated index the query does not use makes the join dynamic: a row
    whose keys are strings scans the foreign collection, another seeks the
    index, each pinging as its own join does."""
    _set(servers, iterations)

    def mixed(db: Any, local: int, foreign: int) -> None:
        db.c.insert_many(
            [{"_id": i, "y": f"s{i % 3}" if i % 3 == 0 else i % 3} for i in range(local)]
        )
        db.d.insert_many(
            [{"_id": i, "y": f"s{i % 3}" if i % 2 == 0 else i % 3} for i in range(foreign)]
        )
        db.d.create_index("y", collation={"locale": "en"})

    kw: dict[str, Any] = {"allowDiskUse": False}
    if batch is not None:
        kw["batchSize"] = batch
    for local, foreign in ((6, 6), (4, 3), (9, 8)):
        answers = []
        for client, is_mongod in ((servers["rust"], False), (servers["mongod"], True)):
            lines, entries = logged(
                client,
                is_mongod,
                lambda db, local=local, foreign=foreign: mixed(db, local, foreign),
                lambda db: list(db.c.aggregate([_lookup_spec()], **kw)),
                prefix="yielddyn",
            )
            answers.append(
                [(a.get("numYields"), a.get("numInterruptChecks")) for _, a in lines]
                + [e.get("numYield") for e in entries]
            )
        assert answers[1][0][0] is not None, answers
        same(
            {"l": local, "f": foreign, "answer": answers[0]},
            {"l": local, "f": foreign, "answer": answers[1]},
        )


_CLASSIC_SHAPES: list[tuple[str, list[dict]]] = [
    ("lookup_unwind", [_lookup_spec(), {"$unwind": "$j"}]),
    (
        "lookup_unwind_preserve",
        [_lookup_spec(), {"$unwind": {"path": "$j", "preserveNullAndEmptyArrays": True}}],
    ),
    ("lookup_unwind_match", [_lookup_spec(), {"$unwind": "$j"}, {"$match": {"x": {"$gte": 1}}}]),
    ("lookup_unwind_limit", [_lookup_spec(), {"$unwind": "$j"}, {"$limit": 3}]),
    (
        "sub_correlated",
        [
            {
                "$lookup": {
                    "from": "d",
                    "let": {"v": "$y"},
                    "pipeline": [{"$match": {"$expr": {"$eq": ["$y", "$$v"]}}}],
                    "as": "j",
                }
            }
        ],
    ),
    (
        "sub_uncorrelated",
        [{"$lookup": {"from": "d", "pipeline": [{"$match": {"y": 1}}], "as": "j"}}],
    ),
    ("sub_all", [{"$lookup": {"from": "d", "pipeline": [], "as": "j"}}]),
    (
        "sub_sort",
        [
            {
                "$lookup": {
                    "from": "d",
                    "pipeline": [{"$match": {"y": 1}}, {"$sort": {"x": -1}}],
                    "as": "j",
                }
            }
        ],
    ),
    (
        "sub_group",
        [
            {
                "$lookup": {
                    "from": "d",
                    "pipeline": [{"$match": {"y": 1}}, {"$group": {"_id": None, "n": {"$sum": 1}}}],
                    "as": "j",
                }
            }
        ],
    ),
]


@pytest.mark.parametrize("iterations", [1, 3, 10])
@pytest.mark.parametrize(("name", "pipeline"), _CLASSIC_SHAPES, ids=[s[0] for s in _CLASSIC_SHAPES])
def test_a_lookup_mongod_runs_in_the_classic_engine_pings_for_each_sub_pipeline_executor(
    servers: dict[str, Any], iterations: int, name: str, pipeline: list[dict]
) -> None:
    """The query a `$lookup` runs for each local row is planned under the plan
    cache (`setForcePlanCache`): its trial period works the plan to its end,
    pinging before each work, and its executor then hands out the buffered
    results and finds the plan at its end, pinging for each, over a tracker
    that starts again once the plan is chosen (`MultiPlanStage::pickBestPlan`,
    `CachedPlanStage::pickBestPlan`, r8.2.11): `works + results + 1` for each
    executor, beside the local rows' own `rows + 1`."""
    _set(servers, iterations)
    _compare_joins(servers, pipeline, ((4, 6), (1, 1), (3, 0), (6, 6), (5, 3)))


@pytest.mark.parametrize("iterations", [1, 2, 3, 7])
@pytest.mark.parametrize("batch", [None, 2])
def test_a_sub_pipeline_stopped_by_its_limit_pings_through_its_trial(
    servers: dict[str, Any], iterations: int, batch: int | None
) -> None:
    """The trial of a sub-pipeline with a `$limit` stops at the limit's first
    results, so the pings before the plan is chosen are fewer than its works:
    the trial's works are the plan's up to the limit's last result, and its
    executor's are the results it buffered and the limit's end (a tracker
    for each), at any iterations (`MultiPlanStage::pickBestPlan`,
    `CachedPlanStage::pickBestPlan`, r8.2.11; RM-355)."""
    _set(servers, iterations)
    kw = {} if batch is None else {"batchSize": batch}
    for limit, match in ((1, True), (2, True), (3, False), (50, False)):
        stages: list[dict] = [{"$match": {"y": 1}}] if match else []
        spec = [{"$lookup": {"from": "d", "pipeline": [*stages, {"$limit": limit}], "as": "j"}}]
        for local, foreign in ((4, 6), (1, 1), (6, 6), (3, 120)):
            mongod = _joined_lines(servers["mongod"], True, local, foreign, spec, **kw)
            rust = _joined_lines(servers["rust"], False, local, foreign, spec, **kw)
            same(rust, mongod)


_BIG_SUB_PIPELINES: list[tuple[str, list[dict]]] = [
    ("all", []),
    ("match_all", [{"$match": {"y": {"$gte": 0}}}]),
    ("project", [{"$match": {"y": {"$gte": 0}}}, {"$project": {"x": 1}}]),
    ("limit_past_trial", [{"$limit": 150}]),
    ("match_limit_past_trial", [{"$match": {"y": {"$gte": 1}}}, {"$limit": 150}]),
]


@pytest.mark.parametrize("iterations", [1, 2, 3, 7])
@pytest.mark.parametrize(
    ("name", "stages"), _BIG_SUB_PIPELINES, ids=[s[0] for s in _BIG_SUB_PIPELINES]
)
def test_a_sub_pipeline_past_its_trial_or_first_load_pings_a_tracker_for_each(
    servers: dict[str, Any], iterations: int, name: str, stages: list[dict]
) -> None:
    """A query that returns more than 31 results fills more than the first
    load of its cursor stage (32 results, then twice as many, with no `$limit`
    pushed down: `DocumentSourceCursor::pullDataFromExecutor`), each load over
    a tracker of its own; one that returns 101 results ends its trial there,
    the plan's later works the executor's. Over a foreign side of 50 to 600
    documents."""
    _set(servers, iterations)
    spec = [{"$lookup": {"from": "d", "pipeline": stages, "as": "j"}}]
    for local, foreign in ((1, 50), (3, 100), (2, 101), (3, 102), (2, 260), (1, 33), (1, 600)):
        mongod = _joined_lines(servers["mongod"], True, local, foreign, spec)
        rust = _joined_lines(servers["rust"], False, local, foreign, spec)
        same(rust, mongod)


_SKIPPED: list[tuple[str, list[dict]]] = [
    ("skip", [{"$skip": 1}]),
    ("match_skip", [{"$match": {"y": 1}}, {"$skip": 1}]),
    ("skip_limit", [{"$skip": 2}, {"$limit": 1}]),
    ("match_skip_limit", [{"$match": {"y": {"$gte": 1}}}, {"$skip": 1}, {"$limit": 2}]),
    ("skip_past_the_end", [{"$skip": 200}]),
    ("skip_into_a_second_load", [{"$skip": 5}]),
    ("skip_and_a_big_limit", [{"$skip": 3}, {"$limit": 120}]),
]


@pytest.mark.parametrize("iterations", [1, 2, 3, 12])
@pytest.mark.parametrize(("name", "stages"), _SKIPPED, ids=[s[0] for s in _SKIPPED])
def test_a_sub_pipeline_with_a_skip_counts_the_works_the_skip_discards(
    servers: dict[str, Any], iterations: int, name: str, stages: list[dict]
) -> None:
    """A `$skip` pushed into the query is a `SKIP` stage whose works that
    return nothing are the plan's like any other: they are in the trial's
    works and the executor's, whatever the iterations."""
    _set(servers, iterations)
    spec = [{"$lookup": {"from": "d", "pipeline": stages, "as": "j"}}]
    for local, foreign in ((1, 6), (3, 6), (2, 50), (1, 0), (2, 260), (1, 106)):
        mongod = _joined_lines(servers["mongod"], True, local, foreign, spec)
        rust = _joined_lines(servers["rust"], False, local, foreign, spec)
        same(rust, mongod)


def _correlated(extra: list[dict]) -> dict:
    return {
        "$lookup": {
            "from": "d",
            "let": {"ly": "$y"},
            "pipeline": [{"$match": {"$expr": {"$eq": ["$y", "$$ly"]}}}, *extra],
            "as": "j",
        }
    }


@pytest.mark.parametrize("iterations", [1, 2, 3, 10])
@pytest.mark.parametrize("limit", [2, 40])
def test_a_sub_pipeline_left_part_way_by_a_limit_counts_only_the_loads_it_asked_for(
    servers: dict[str, Any], iterations: int, limit: int
) -> None:
    """An `$unwind` that the `$lookup` takes in, behind a `$limit`: the
    cursor takes the first results of the first row's sub-pipeline and asks
    for no more, so its executor has made only the loads its cursor stage was
    asked for (`DocumentSourceCursor::loadBatch` loads when its buffer is
    spent), and no lock, interrupt check or pipeline tick belongs to a load
    after the one holding the last result the cursor took. Each line's yields
    and interrupt checks are mongod's, over foreign sides of one to four
    loads (RM-355; this server read the rest of the query to learn the
    plan's works and counted that read's locks and checks, one to three
    checks over)."""
    _set(servers, iterations)
    spec = [_correlated([]), {"$unwind": "$j"}, {"$limit": limit}]
    shapes = ((3, 6), (4, 50), (2, 31), (2, 3), (3, 0), (2, 96), (2, 105), (4, 300), (3, 400))
    for local, foreign in shapes:
        mongod = _joined_lines(servers["mongod"], True, local, foreign, spec)
        rust = _joined_lines(servers["rust"], False, local, foreign, spec)
        if foreign >= 96:
            assert all(m[1] is not None for m in mongod if isinstance(m, tuple)), mongod
        same(
            {"local": local, "foreign": foreign, "answer": rust},
            {"local": local, "foreign": foreign, "answer": mongod},
        )


_GROUPED_SHAPES: list[tuple[str, list[dict]]] = [
    ("lookup_group", [_lookup_spec(), {"$group": {"_id": "$y", "n": {"$sum": 1}}}]),
    (
        "match_lookup_group",
        [
            {"$match": {"x": {"$gt": 1}}},
            _lookup_spec(),
            {"$group": {"_id": "$y", "n": {"$sum": 1}}},
        ],
    ),
    (
        "two_lookups_group",
        [_lookup_spec(), _lookup_spec("y", "x"), {"$group": {"_id": "$x", "n": {"$sum": 1}}}],
    ),
]


@pytest.mark.parametrize("iterations", [1, 3, 10])
@pytest.mark.parametrize(("name", "pipeline"), _GROUPED_SHAPES, ids=[s[0] for s in _GROUPED_SHAPES])
@pytest.mark.parametrize("join", ["hash", "index", "nested"])
def test_a_lookup_under_a_group_pings_for_the_join_and_the_groups(
    servers: dict[str, Any], iterations: int, name: str, pipeline: list[dict], join: str
) -> None:
    """The `$group` reads every row the join makes: the local rows' pings, the
    join's, and the `HashAggStage`'s for each group and its end, added."""
    _set(servers, iterations)
    kw = {"allowDiskUse": False} if join == "nested" else {}
    _compare_joins(
        servers, pipeline, ((4, 6), (3, 0), (12, 12)), "y" if join == "index" else None, **kw
    )


_SORTED_GROUPS: list[tuple[str, list[dict]]] = [
    ("sort_group", [{"$sort": {"y": 1}}, {"$group": {"_id": "$x", "c": {"$sum": 1}}}]),
    ("sort_desc_group", [{"$sort": {"x": -1}}, {"$group": {"_id": "$x", "c": {"$sum": 1}}}]),
    (
        "sort_limit_group",
        [{"$sort": {"y": 1}}, {"$limit": 50}, {"$group": {"_id": "$x", "c": {"$sum": 1}}}],
    ),
    (
        "sort_group_project",
        [{"$sort": {"y": 1}}, {"$group": {"_id": "$x", "c": {"$sum": 1}}}, {"$project": {"c": 1}}],
    ),
]


def _group_lines(client: Any, is_mongod: bool, n: int, pipeline: list[dict]) -> list:
    """`(numYields, numInterruptChecks)` of each operation's line, and the
    profile entries' yields, of `pipeline` over `n` documents of `c`."""
    lines, entries = logged(
        client,
        is_mongod,
        lambda db: _seed(db, n, False),
        lambda db: list(db.c.aggregate(pipeline)),
        prefix="yieldsortgroup",
    )
    return [(a.get("numYields"), a.get("numInterruptChecks")) for _, a in lines] + [
        e.get("numYield") for e in entries
    ]


@pytest.mark.parametrize("iterations", [1, 3, 10])
@pytest.mark.parametrize(("name", "pipeline"), _SORTED_GROUPS, ids=[s[0] for s in _SORTED_GROUPS])
def test_a_sort_under_a_group_counts_its_pings_and_its_checks(
    servers: dict[str, Any], iterations: int, name: str, pipeline: list[dict]
) -> None:
    """The slot-based sort the find layer hands the `$group`, which its
    `SortStage::getNext` pings for each row it returns and for its end
    (r8.2.11, `sort_stage_sort_impl.cpp`), has no cursor stage over it: the
    query layer runs the whole pipeline, so each yield and the planner count
    their interrupt checks as a `find`'s do (a few groups, and past the
    cursor stage's first buffer of 32)."""
    _set(servers, iterations)
    for n in (5, 40, 70):
        got = {
            "rust": _group_lines(servers["rust"], False, n, pipeline),
            "mongod": _group_lines(servers["mongod"], True, n, pipeline),
        }
        same({"n": n, "answer": got["rust"]}, {"n": n, "answer": got["mongod"]})


@pytest.mark.parametrize("iterations", [1, 3, 10, 50])
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$group": {"_id": "$x", "c": {"$sum": 1}}}, {"$sort": {"c": 1, "_id": 1}}],
        [
            {"$group": {"_id": "$x", "c": {"$sum": 1}}},
            {"$project": {"c": 1}},
            {"$sort": {"_id": -1}},
        ],
        [{"$group": {"_id": "$x", "c": {"$sum": 1}}}, {"$sort": {"_id": 1}}, {"$limit": 5}],
        [{"$group": {"_id": "$x", "c": {"$sum": 1}}}, {"$match": {"c": 1}}, {"$sort": {"_id": 1}}],
    ],
    ids=["sort", "project_sort", "sort_limit", "match_sort"],
)
def test_a_sort_behind_32_groups_pings_over_the_one_tracker(
    servers: dict[str, Any], iterations: int, pipeline: list[dict]
) -> None:
    """The `$sort` after the `$group` is the classic engine's, which takes
    every group through the cursor stage's buffers (32, then twice as many)
    for the first batch: the plan's `2 * groups + 2` pings are all over one
    tracker, whatever the buffers (measured 8.2.11 at 1, 3, 10 and 50
    iterations over 20 to 150 groups). Its interrupt checks are not counted
    too."""
    _set(servers, iterations)

    for n in (5, 20, 40, 70, 100, 150):
        mongod = _group_lines(servers["mongod"], True, n, pipeline)
        rust = _group_lines(servers["rust"], False, n, pipeline)
        assert mongod[0][0] is not None, mongod
        # A tail past a `$project`, `$match` or `$limit` prints no checks.
        if rust[0][1] is None:
            rust, mongod = [rust[0][0], rust[-1]], [mongod[0][0], mongod[-1]]
        same({"n": n, "answer": rust}, {"n": n, "answer": mongod})
