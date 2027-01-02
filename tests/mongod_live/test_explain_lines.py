"""The `Slow query` line and profile entry of an `explain`, against mongod
(measured 8.2.11, 2027-01-02): the plan it explained is named as the command's
own line names it, its locks are the command's, and nothing it examined is
counted."""

from __future__ import annotations

import json
from typing import Any

import pytest

from tests.backlog.opdebug import fresh

from .conftest import same as _same
from .conftest import unyielding
from .test_command_options import _raw

TWO = {"a": {"$gt": 2}, "b": 1}
MATCH = [{"$match": {"a": 1}}]
GROUP = [{"$group": {"_id": "$a"}}]
JOIN = {"from": "q", "localField": "a", "foreignField": "x", "as": "z"}


def _reads(coll: str) -> dict[str, dict[str, Any]]:
    return {
        "find": {"find": coll, "filter": {"a": 1}},
        "find all": {"find": coll, "filter": {"c": 1}},
        "find two": {"find": coll, "filter": TWO},
        "find id": {"find": coll, "filter": {"_id": 1}},
        "find sort": {"find": coll, "sort": {"c": 1}},
        "count": {"count": coll, "query": {"a": 1}},
        "count all": {"count": coll},
        "distinct": {"distinct": coll, "key": "a"},
        "distinct of": {"distinct": coll, "key": "c", "query": {"a": 1}},
        "aggregate": {"aggregate": coll, "pipeline": MATCH, "cursor": {}},
        "group": {"aggregate": coll, "pipeline": GROUP, "cursor": {}},
        "facet": {
            "aggregate": coll,
            "pipeline": [{"$facet": {"n": [{"$sort": {"c": 1}}]}}],
            "cursor": {},
        },
    }


def _writes(coll: str) -> dict[str, dict[str, Any]]:
    to = {"$set": {"z": 1}}
    return {
        "update": {"update": coll, "updates": [{"q": {"a": 1}, "u": to}]},
        "update two": {"update": coll, "updates": [{"q": TWO, "u": to}]},
        "update id": {"update": coll, "updates": [{"q": {"_id": 1}, "u": to}]},
        "delete": {"delete": coll, "deletes": [{"q": {"a": 1}, "limit": 0}]},
        "findAndModify": {"findAndModify": coll, "query": {"a": 1}, "update": to},
        "remove": {"findAndModify": coll, "query": {"_id": 1}, "remove": True},
    }


REFUSED: dict[str, dict[str, Any]] = {
    "bad filter": {"find": "p", "filter": {"$foo": 1}},
    "bad hint": {"find": "p", "hint": "zz"},
    "bad stage": {"aggregate": "p", "pipeline": [{"$foo": 1}], "cursor": {}},
    "two": {"update": "p", "updates": [{"q": {}, "u": {}}] * 2},
}
OTHERS: dict[str, dict[str, Any]] = {
    "join": {"aggregate": "p", "pipeline": [{"$lookup": JOIN}], "cursor": {}},
    "documents": {"aggregate": 1, "pipeline": [{"$documents": [{"a": 1}]}], "cursor": {}},
}
FIELDS = (
    "type",
    "op",
    "ns",
    "collectionType",
    "planSummary",
    "planCacheKey",
    "planCacheShapeHash",
    "queryHash",
    "queryFramework",
    "keysExamined",
    "docsExamined",
    "nreturned",
    "cursorExhausted",
    "hasSortStage",
    "fromMultiPlanner",
    "fromPlanCache",
    "execStats",
    "locks",
    "errCode",
)


def same(ours: dict[str, Any], theirs: dict[str, Any]) -> None:
    """The explains whose notes differ, if any."""
    differ = [k for k in theirs if ours.get(k) != theirs[k]]
    _same({k: ours.get(k) for k in differ}, {k: theirs[k] for k in differ})


def _notes(client: Any, commands: dict[str, dict[str, Any]], profiled: bool) -> dict[str, Any]:
    name = fresh("explainlines")
    db = client[name]
    db.p.insert_many([{"_id": i, "a": i, "b": 1, "c": i} for i in range(50)])
    db.p.create_index("a")
    db.p.create_index("b")
    db.q.insert_many([{"_id": i, "x": i} for i in range(5)])
    db.command("create", "v", viewOn="p", pipeline=[{"$match": {"a": 1}}])
    settings = client.admin.command("profile", -1)
    client.admin.command("profile", 0, slowms=-1)
    if profiled:
        db.command("profile", 2, slowms=-1)
    out: dict[str, Any] = {}
    try:
        with unyielding(client), _raw(client) as send:
            for k, command in commands.items():
                send({**command, "comment": k}, name)
                if profiled:
                    found = list(db["system.profile"].find({"command.comment": k}))
                else:
                    found = [
                        line["attr"]
                        for line in map(
                            json.loads, client.admin.command("getLog", "global")["log"][-20:]
                        )
                        if line.get("msg") == "Slow query"
                        and line["attr"].get("command", {}).get("comment") == k
                    ]
                notes = [
                    {f: e[f] for f in FIELDS if f in e} | {"timed": "planningTimeMicros" in e}
                    for e in found
                ]
                out[k] = json.loads(json.dumps(notes, default=str).replace(name, "DB"))
    finally:
        client.admin.command("profile", 0, slowms=settings["slowms"])
        client.drop_database(name)
    return out


@pytest.mark.parametrize("profiled", [False, True], ids=["line", "profile"])
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize("coll", ["p", "v", "missing"])
def test_what_an_explain_says_of_itself(
    rust_mongo: Any, mongod: Any, coll: str, verbosity: str, profiled: bool
) -> None:
    explained = _reads(coll) | (_writes(coll) if coll != "v" else {})
    explained |= (REFUSED | OTHERS) if coll == "p" else {}
    commands: dict[str, dict[str, Any]] = {
        k: {"explain": x, "verbosity": verbosity} for k, x in explained.items()
    }
    for k, pipeline in {"match": MATCH, "group": GROUP}.items():
        commands[f"inline {k}"] = {"aggregate": coll, "pipeline": pipeline, "explain": True}
    theirs = _notes(mongod, commands, profiled)
    assert sum(map(len, theirs.values())) > 10, "too little to compare"
    same(_notes(rust_mongo, commands, profiled), theirs)
