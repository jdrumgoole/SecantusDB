"""RM-824: the winner of a multi-plan trial that ran out during the trial
reported one `works` fewer than mongod, whose executor works it once more
after draining what the trial buffered. A trial that a full batch ended adds
nothing. Measured on mongod 8.2.11, 2026-11-28: on a plain collection of 2,000
documents with `a_1` and `b_1`, a `find` of `{a: 1, b: 1}` has winning stages
FETCH `works` 22 over IXSCAN `works` 21; this server (0.5.3-beta.199) says
21 over 21. The rejected plans' counters already match.
"""

from __future__ import annotations

from typing import Any

import pytest

DB = "rm_824"
CASES = [
    {"a": 1, "b": 1},
    {"a": {"$lt": 50}, "b": {"$lt": 5}},
    {"a": 3, "b": {"$gte": 0}},
]


def _works(client: Any) -> list:
    db = client[DB]
    db.drop_collection("c")
    db.c.insert_many([{"_id": i, "a": i % 100, "b": (i // 20) % 100} for i in range(2000)])
    db.c.create_index("a")
    db.c.create_index("b")
    out = []
    for flt in CASES:
        stats = db.command({"explain": {"find": "c", "filter": flt}, "verbosity": "executionStats"})
        stage = stats["executionStats"]["executionStages"]
        rows = []
        while True:
            rows.append((stage["stage"], stage["works"], stage["advanced"], stage["needTime"]))
            if "inputStage" not in stage:
                break
            stage = stage["inputStage"]
        out.append(rows)
    return out


@pytest.mark.backlog_fixed("RM-824")
def test_the_winners_works_count_the_final_eof_run(rust_mongo: Any, mongod: Any) -> None:
    expected = _works(mongod)
    assert expected[0] == [("FETCH", 22, 0, 20), ("IXSCAN", 21, 20, 0)], expected
    assert _works(rust_mongo) == expected


def _counts(stage: dict) -> dict:
    keep = ("stage", "works", "advanced", "needTime", "isEOF", "dupsTested", "dupsDropped")
    out: dict = {k: stage[k] for k in keep if k in stage}
    below = [stage["inputStage"]] if "inputStage" in stage else stage.get("inputStages", [])
    out["inputs"] = [_counts(s) for s in below]
    return out


def _fill(client: Any) -> Any:
    db = client[DB]
    db.drop_collection("c")
    db.c.insert_many([{"_id": i, "a": i % 100, "b": (i // 20) % 100} for i in range(2000)])
    db.c.create_index("a")
    db.c.create_index("b")
    return db


@pytest.mark.backlog_fixed("RM-955")
def test_an_or_counts_the_duplicates_it_tested(rust_mongo: Any, mongod: Any) -> None:
    """An OR stage listed no `dupsTested` or `dupsDropped`. Measured on
    mongod 8.2.11, 2026-12-01."""

    def ask(client: Any) -> dict:
        find = {"find": "c", "filter": {"$or": [{"a": {"$lt": 3}}, {"b": {"$lt": 3}}]}}
        e = _fill(client).command("explain", find, verbosity="executionStats")
        return _counts(e["executionStats"]["executionStages"])

    expected = ask(mongod)
    assert "'dupsDropped': 3" in str(expected), expected
    assert "'stage': 'OR'" in str(expected), expected
    assert ask(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-956")
def test_a_short_batch_runs_the_cursors_plan_to_its_end(rust_mongo: Any, mongod: Any) -> None:
    """A `$cursor` whose batch came back short (20 documents of 32) had read
    its plan to EOF, and was counted as stopping at its last document.
    Measured on mongod 8.2.11, 2026-12-01: FETCH and IXSCAN `works` 21 where
    one plan was tried, FETCH 22 after a trial; 96 documents fill two
    batches."""

    def ask(client: Any) -> list:
        db = _fill(client)
        out = []
        for match, limit in (
            ({"a": 3}, 2),
            ({"a": 3, "b": {"$gte": 0}}, 2),
            ({"a": {"$lt": 50}, "b": {"$lt": 50}}, 2),
            ({"a": {"$lt": 50}, "b": {"$lt": 50}}, 150),
        ):
            pipeline = [{"$match": match}, {"$_internalInhibitOptimization": {}}, {"$limit": limit}]
            e = db.command(
                "explain",
                {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
                verbosity="executionStats",
            )
            ran = e["stages"][0]["$cursor"]["executionStats"]["executionStages"]
            out.append(_counts(ran))
        return out

    expected = ask(mongod)
    assert [s["works"] for s in expected[:2]] == [21, 22], expected
    assert ask(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-957")
def test_the_rejected_plans_of_a_contained_or_are_in_mongods_order(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 (2026-12-01) lists the `OR` of `b_1` and `a_1_b_1`, then
    `t_1`, in the order it tries them; this server listed them the other way
    round."""

    def ask(client: Any) -> list:
        db = client[DB]
        db.drop_collection("c")
        db.c.insert_many(
            [
                {"_id": i, "a": i % 100, "b": (i // 20) % 100, "t": [i % 3, i % 5]}
                for i in range(2000)
            ]
        )
        for ix in ("a", "b", [("a", 1), ("b", 1)], "t"):
            db.c.create_index(ix)
        find = {"find": "c", "filter": {"$or": [{"a": 1}, {"b": 3}], "t": 1}}
        e = db.command("explain", find, verbosity="queryPlanner")
        return [p["inputStage"]["stage"] for p in e["queryPlanner"]["rejectedPlans"]]

    assert ask(mongod) == ["OR", "IXSCAN"]
    assert ask(rust_mongo) == ["OR", "IXSCAN"]
