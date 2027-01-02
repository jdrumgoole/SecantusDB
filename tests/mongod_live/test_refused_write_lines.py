"""The `Slow query` lines and profile entries of writes that are refused or
fail, against mongod (measured 8.2.11, 2027-01-02). Each statement of an
`update` or `delete` has a line of its own however it was refused, with no
plan unless it had one; a `findAndModify` that failed as it ran names its
plan."""

from __future__ import annotations

import json
from datetime import datetime
from typing import Any

import pytest

from tests.backlog.opdebug import fresh

from .conftest import same as _same
from .conftest import unyielding
from .test_command_options import _raw

SET = {"$set": {"z": 1}}
Q = {"meta": 1}
# What is wrong with each statement, by what mongod reads to find it.
QUERIES: dict[str, dict[str, Any]] = {
    "operator": {"q": {"$foo": 1}},
    "operand": {"q": {"a": {"$in": 1}}},
    "expression": {"q": {"$expr": {"$foo": 1}}},
    "variable": {"q": {"$expr": "$$zz"}},
    "text": {"q": {"$text": {"$search": "a"}}},
    "near": {"q": {"g": {"$near": [1, 1]}}},
    "hint": {"q": Q, "hint": "zz"},
    "natural": {"q": Q, "hint": {"$natural": 2}},
    "collation": {"q": {}, "collation": {"locale": "zz"}},
}
UPDATES: dict[str, dict[str, Any]] = {
    "modifier": {"q": {}, "u": {"$foo": {"a": 1}}},
    "conflict": {"q": Q, "u": {"$set": {"a": 1, "a.b": 1}}},
    "inc": {"q": Q, "u": {"$inc": {"q": "x"}}},
    "mul": {"q": Q, "u": {"$mul": {"q": "x"}}},
    "pop": {"q": Q, "u": {"$pop": {"q": 5}}},
    "bit": {"q": Q, "u": {"$bit": {"q": 1}}},
    "each": {"q": Q, "u": {"$push": {"q": {"$each": 1}}}},
    "rename": {"q": Q, "u": {"$rename": {"q": 1}}},
    "currentDate": {"q": Q, "u": {"$currentDate": {"q": 1}}},
    "filter": {"q": {}, "u": {"$set": {"s.$[z]": 1}}},
    "unused filter": {"q": {}, "u": SET, "arrayFilters": [{"y": 1}]},
    "sort": {"q": {}, "u": SET, "sort": {"a": 7}},
    "stage": {"q": {}, "u": [{"$foo": 1}]},
    "empty stage": {"q": {}, "u": [{}]},
    "stage not allowed": {"q": {}, "u": [{"$group": {"_id": 1}}]},
    "stage variable": {"q": {}, "u": [{"$set": {"a": "$$zz"}}]},
    # These fail as they run, with a plan.
    "runs inc": {"q": Q, "u": {"$inc": {"s": 1}}},
    "runs push": {"q": Q, "u": {"$push": {"s": 1}}},
    "runs id": {"q": Q, "u": {"$set": {"_id": 99}}},
    "runs divide": {"q": Q, "u": [{"$set": {"a": {"$divide": [1, 0]}}}]},
    "runs positional": {"q": Q, "u": {"$set": {"q.$": 5}}},
    "runs replace": {"q": Q, "u": {"_id": 99}},
}
META = {"q": {"m": 1}, "u": {"$set": {"m": 1}}, "multi": True}
SERIES: dict[str, dict[str, Any]] = {
    "one": {**META, "multi": False},
    "one unread": {**META, "multi": False, "q": {"$foo": 1}},
    "other field": {**META, "q": {"x": 1}},
    "other operand": {**META, "q": {"x": {"$in": 1}}},
    "expression": {**META, "q": {"$expr": "$$z"}},
    "unread": {**META, "q": {"$foo": 1}},
    "modifier": {**META, "u": {"$foo": {"m": 1}}},
    "modifier of none": {**META, "q": {"m": 99}, "u": {"$foo": {"m": 1}}},
    "inc of none": {**META, "q": {"m": 99}, "u": {"$inc": {"m": "x"}}},
    "filter": {**META, "u": {"$set": {"m.$[z]": 1}}},
    "hint": {**META, "hint": "zz"},
    "hint or": {**META, "q": {"m.a": 1, "$or": [{"m": 1}, {"m": 2}]}, "hint": "zz"},
}
FIELDS = (
    "type",
    "op",
    "ns",
    "collectionType",
    "planSummary",
    "planCacheKey",
    "queryHash",
    "locks",
    "errCode",
    "errMsg",
    "nMatched",
    "ndeleted",
)


def same(ours: dict[str, Any], theirs: dict[str, Any]) -> None:
    """The commands whose answer or notes differ, if any."""
    differ = [k for k in theirs if ours.get(k) != theirs[k]]
    _same({k: ours.get(k) for k in differ}, {k: theirs[k] for k in differ})


def _commands(coll: str) -> dict[str, dict[str, Any]]:
    def fam(s: dict[str, Any]) -> dict[str, Any]:
        rest = {k: s[k] for k in ("hint", "sort", "arrayFilters", "collation") if k in s}
        return {"findAndModify": coll, "query": s["q"], "update": s.get("u", SET), **rest}

    out: dict[str, dict[str, Any]] = {}
    for name, s in (QUERIES | UPDATES).items():
        out[f"update {name}"] = {"update": coll, "updates": [{"u": SET, **s}]}
        out[f"findAndModify {name}"] = fam(s)
    for name, s in QUERIES.items():
        out[f"delete {name}"] = {"delete": coll, "deletes": [{**s, "limit": 1}]}
        rest = {k: s[k] for k in ("hint", "collation") if k in s}
        out[f"remove {name}"] = {"findAndModify": coll, "query": s["q"], "remove": True, **rest}
    bad = [{"q": {"$foo": 1}, "u": SET}, {"q": {"a": {"$in": 1}}, "u": SET}, {"q": Q, "u": SET}]
    for ordered in (True, False):
        out[f"three {ordered}"] = {"update": coll, "updates": bad, "ordered": ordered}
    let = {"let": {"a": {"$foo": 1}}}
    out["update let"] = {"update": coll, "updates": [{"q": Q, "u": SET}], **let}
    out["delete let"] = {"delete": coll, "deletes": [{"q": Q, "limit": 1}], **let}
    contradictions: list[dict[str, Any]] = [
        {},
        {"update": {}, "remove": True},
        {"remove": True, "new": True},
        {"remove": True, "arrayFilters": [{"a": 1}]},
        {"update": [], "arrayFilters": [{"a": 1}]},
        {"remove": True, "fields": {"a": 1, "b": 0}},
        {"remove": True, "fields": {"a": {"$foo": 1}}},
        {"remove": True, "sort": {"a": 7}},
        {"remove": True, "let": {"a": "$$zz"}},
    ]
    for n, extra in enumerate(contradictions):
        out[f"findAndModify options {n}"] = {"findAndModify": coll, "query": Q, **extra}
    return out


def _shown(attr: dict[str, Any]) -> dict[str, Any]:
    shown = {k: attr[k] for k in FIELDS if k in attr}
    timed = {k: k in attr for k in ("planningTimeMicros", "storage")}
    return json.loads(json.dumps(shown | timed, default=str))


def _run(client: Any, commands: dict[str, dict[str, Any]], profiled: bool) -> dict[str, Any]:
    """What each command answers, and its lines, or else its entries."""
    name = fresh("refusedlines")
    db = client[name]
    db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
    db.ts.insert_one({"t": datetime(2026, 1, 1), "m": 1})
    db.p.insert_many([{"_id": i, "meta": i, "t": 1, "s": "x"} for i in range(5)])
    db.p.create_index([("meta", 1), ("t", 1)])
    settings = client.admin.command("profile", -1)
    if profiled:
        db.command("profile", 2, slowms=100_000)
    else:
        client.admin.command("profile", 0, slowms=-1)
    out: dict[str, Any] = {}
    try:
        with unyielding(client), _raw(client) as send:
            for k, command in commands.items():
                reply = send({**command, "comment": k}, name)
                answer = reply  # an error is a list
                if isinstance(reply, dict):
                    answer = {f: reply.get(f) for f in ("ok", "n", "value", "writeErrors")}
                if profiled:
                    found = db["system.profile"].find(
                        {"command.comment": k}, sort=[("$natural", 1)]
                    )
                    notes = [_shown(e) for e in found]
                else:
                    notes = []
                    for raw in client.admin.command("getLog", "global")["log"][-20:]:
                        line = json.loads(raw)
                        attr = line.get("attr", {})
                        of = attr.get("command", {})
                        if line.get("msg") == "Slow query" and of.get("comment") == k:
                            notes.append(_shown(attr))
                out[k] = json.loads(json.dumps([answer, notes], default=str).replace(name, "DB"))
    finally:
        client.admin.command("profile", 0, slowms=settings["slowms"])
        client.drop_database(name)
    return out


@pytest.mark.parametrize("profiled", [False, True], ids=["line", "profile"])
@pytest.mark.parametrize("coll", ["p", "missing"])
def test_what_a_refused_write_says(
    rust_mongo: Any, mongod_rs: Any, coll: str, profiled: bool
) -> None:
    commands = _commands(coll)
    theirs = _run(mongod_rs, commands, profiled)
    assert sum(len(notes) for _, notes in theirs.values()) > 30, "too little to compare"
    same(_run(rust_mongo, commands, profiled), theirs)


@pytest.mark.parametrize("profiled", [False, True], ids=["line", "profile"])
def test_what_a_refused_update_of_a_time_series_says(
    rust_mongo: Any, mongod_rs: Any, profiled: bool
) -> None:
    commands = {k: {"update": "ts", "updates": [s]} for k, s in SERIES.items()}
    theirs = _run(mongod_rs, commands, profiled)
    assert any(notes for _, notes in theirs.values()), "nothing to compare"
    same(_run(rust_mongo, commands, profiled), theirs)
