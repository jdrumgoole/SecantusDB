"""A gap found while fixing RM-390's CI test (2026-11-13): a read whose plan
two indexes contest reads every match on this server, where mongod 8.2.11
stops once the read has what it needs.

The reference is mongod, asked live (`mongod_rs`, a one-member replica set);
the Rust server is `secantusd-mdb` (`rust_mongo`). A read that stops at its
limit costs the same over 10,000 documents and 100,000, one that reads every
match costs ten times as much. Each test counts that cost rather than timing
it (RM-728: wall time moved with the machine and failed on CI, mongod's own
explain going from 0.91 to 3.21 ms in run 46605220923). The find and the
write compare what `explain` says each plan examined. The explain at
`queryPlanner` reports no counts, so it compares what `serverStatus` says the
trial did (`metrics.query.multiPlanner`, RM-856), and how many storage reads
each server made (`wiredTiger.cursor`).
"""

from __future__ import annotations

from typing import Any

import pytest

_QUERY = {"a": {"$gte": 0}, "b": {"$gte": 0}}

#: How many explains `_explain_cost` measures at each size.
_RUNS = 15


def _seed(db: Any, n: int) -> None:
    db.drop_collection("c")
    for start in range(0, n, 10_000):
        db.c.insert_many(
            [{"_id": i, "a": i, "b": i % 7, "n": 0} for i in range(start, min(n, start + 10_000))]
        )
    db.c.create_index("a")
    db.c.create_index("b")


def _counters(client: Any) -> dict[str, int]:
    """The plan trials' counters and the storage engine's cursor reads."""
    status = client.admin.command("serverStatus")
    multi = status["metrics"]["query"]["multiPlanner"]
    cursor = status["wiredTiger"]["cursor"]
    return {
        "classicCount": multi["classicCount"],
        "classicNumPlans": multi["classicNumPlans"],
        "classicWorks": multi["classicWorks"],
        "hitResultsLimit": multi["stoppingCondition"]["hitResultsLimit"],
        "reads": cursor["cursor next calls"] + cursor["cursor prev calls"],
    }


def _explain_cost(client: Any) -> dict[int, dict[str, int]]:
    """What an explain at `queryPlanner` of the contested find with a limit
    adds to `_counters`, over 10,000 documents and 100,000: the fewest of
    `_RUNS` runs. The storage counters are the whole server's, and both
    servers read in the background while idle (2026-12-01, half-second
    windows: mongod 8.2.11 0 to 2 reads, this server 2), so one window in
    eight here carried a read that was not the explain's, and CI run
    46623998385 found one in all three of its windows at 100,000 (3,520
    against 3,519). Another thread only adds reads, so the fewest is the
    explain's own; the first run, which also builds what later ones reuse
    (4 reads more), never is."""
    db = client["rm_found_contested_reads"]
    out: dict[int, dict[str, int]] = {}
    try:
        for n in (10_000, 100_000):
            _seed(db, n)
            runs = []
            for _ in range(_RUNS):
                before = _counters(client)
                db.command(
                    "explain",
                    {"find": "c", "filter": _QUERY, "limit": 101},
                    verbosity="queryPlanner",
                )
                after = _counters(client)
                runs.append({k: after[k] - before[k] for k in after})
            out[n] = {k: min(r[k] for r in runs) for k in runs[0]}
    finally:
        client.drop_database("rm_found_contested_reads")
    return out


def _examined(client: Any) -> dict[int, dict[str, list]]:
    """What `explain` at `allPlansExecution` says the contested find with a
    limit and the contested updateOne examined, over 10,000 documents and
    100,000: `[nReturned, totalKeysExamined, totalDocsExamined]` for the
    winning plan, then for each plan of the trial, sorted."""
    db = client["rm_found_contested_reads"]
    commands = {
        "find with a limit": {"find": "c", "filter": _QUERY, "limit": 101},
        "updateOne": {"update": "c", "updates": [{"q": _QUERY, "u": {"$inc": {"z": 1}}}]},
    }
    counts = ("nReturned", "totalKeysExamined", "totalDocsExamined")
    out: dict[int, dict[str, list]] = {}
    try:
        for n in (10_000, 100_000):
            _seed(db, n)
            out[n] = {}
            for name, command in commands.items():
                stats = db.command("explain", command, verbosity="allPlansExecution")[
                    "executionStats"
                ]
                trial = sorted([p.get(k) for k in counts] for p in stats["allPlansExecution"])
                out[n][name] = [[stats[k] for k in counts], *trial]
    finally:
        client.drop_database("rm_found_contested_reads")
    return out


@pytest.mark.backlog_fixed("RM-610")
def test_a_contested_find_and_write_of_one_cost_what_they_return(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """A contested find with a limit and a contested updateOne read every
    match before their trial; since RM-610 the trial reads only what its
    plans reach. mongod 8.2.11 examines 101 keys and 101 documents in the
    winning plan and in each of the trial's three, over 10,000 documents and
    over 100,000 (the find returns 101), and so does this server. Counted,
    not timed (RM-728)."""
    theirs = _examined(mongod_rs)
    assert theirs[10_000] == theirs[100_000], theirs
    assert theirs[100_000]["find with a limit"][0] == [101, 101, 101], theirs
    assert _examined(rust_mongo) == theirs


@pytest.mark.backlog_fixed("RM-610")
def test_a_contested_read_costs_what_it_returns(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod's cost of an explain at `queryPlanner` is flat in the
    collection's size; this server's grew with it, as explain read the
    whole collection first, until RM-610 tried its plans over what they
    reach. mongod 8.2.11 runs one trial of two plans, 202 works, both
    stopping at the limit, and reads 202 entries at both sizes; this server
    runs the same trial and reads the same number of entries at both sizes
    (2026-12-01: 3,523, as its trial reads ahead of the plans)."""
    theirs = _explain_cost(mongod_rs)
    assert theirs[10_000] == theirs[100_000], theirs
    assert theirs[100_000]["classicWorks"] == 202, theirs
    ours = _explain_cost(rust_mongo)
    assert ours[10_000] == ours[100_000], ours
    trial = ("classicCount", "classicNumPlans", "classicWorks", "hitResultsLimit")
    assert {k: ours[100_000][k] for k in trial} == {k: theirs[100_000][k] for k in trial}
