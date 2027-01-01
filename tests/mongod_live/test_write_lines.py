"""The `Slow query` lines of writes by where they write, and what a cursor's
`getMore` says in the profile, against mongod (measured 8.2.11, 2027-01-01):
the kind of collection each line names, the locks of a write to `local`,
which waits for no write concern, and the lines of a `rawData` write."""

from __future__ import annotations

import json
from datetime import datetime
from typing import Any

import pytest

from tests.backlog.opdebug import fresh

from .conftest import same
from .test_command_options import _raw

SET = {"$set": {"meta": 7}}
# Each writes something: one that matches nothing reads the latest write's time
# under one more lock or not, on both servers, as another write comes just
# before it (measured: 149 of 150 one way on an idle server, 150 of 150 the
# other beside six writers).
COMMANDS: list[dict[str, Any]] = [
    {"insert": "", "documents": [{"meta": 5}]},
    {"update": "", "updates": [{"q": {"meta": 1}, "u": SET}]},
    {"findAndModify": "", "query": {"meta": 7}, "update": {"$set": {"meta": 8}}},
    {"findAndModify": "", "query": {"meta": 8}, "remove": True},
    {"delete": "", "deletes": [{"q": {"meta": 2}, "limit": 0}]},
]
FIELDS = ("type", "ns", "collectionType", "planSummary", "planCacheKey", "locks")


def _lines(client: Any, db: str, commands: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """The lines of `commands`, each told from the others by its comment."""
    settings = client.admin.command("profile", -1)
    client.admin.command("profile", 0, slowms=-1)
    try:
        with _raw(client) as send:
            for n, command in enumerate(commands):
                send({**command, "comment": f"{db} {n}"}, db)
    finally:
        log = client.admin.command("getLog", "global")["log"]
        client.admin.command("profile", 0, slowms=settings["slowms"])
    marks = {f"{db} {n}" for n in range(len(commands))}
    lines = []
    for raw in log:
        entry = json.loads(raw)
        attr = entry.get("attr", {})
        if entry.get("msg") == "Slow query" and attr["command"].get("comment") in marks:
            line = {k: attr.get(k) for k in FIELDS} | {"of": attr["command"]["comment"]}
            lines.append(json.loads(json.dumps(line).replace(db, "DB")))
    return lines


@pytest.mark.parametrize("kind", ["normal", "system", "raw"])
def test_the_lines_of_writes(rust_mongo: Any, mongod_rs: Any, kind: str) -> None:
    coll = {"normal": "c", "system": "system.js", "raw": "ts"}[kind]
    extra = {"rawData": True} if kind == "raw" else {}
    # A raw insert of no bucket is refused, by each server with its own words.
    commands = [{**c, next(iter(c)): coll, **extra} for c in COMMANDS[kind != "normal" :]]
    name = fresh("writelines")

    def run(client: Any) -> Any:
        db = client[name]
        if kind == "raw":
            db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
            db.ts.insert_many([{"t": datetime(2026, 1, 1), "m": m} for m in (1, 2)])
        else:
            db[coll].insert_many([{"_id": str(m), "meta": m, "value": 1} for m in (1, 2)])
        try:
            return _lines(client, name, commands)
        finally:
            client.drop_database(name)

    theirs = run(mongod_rs)
    assert theirs, "no line to compare"
    same(run(rust_mongo), theirs)


@pytest.mark.parametrize(
    "concern", [None, {"w": 1}, {"j": True}, {"w": "majority"}], ids=["default", "w1", "j", "maj"]
)
def test_a_write_to_local_waits_for_no_write_concern(
    rust_mongo: Any, mongod_rs: Any, concern: dict[str, Any] | None
) -> None:
    coll = fresh("writelines")
    extra = {"writeConcern": concern} if concern else {}
    commands = [{**c, next(iter(c)): coll, **extra} for c in COMMANDS]

    def run(client: Any) -> Any:
        try:
            return _lines(client, "local", commands)
        finally:
            client.local.drop_collection(coll)

    theirs = run(mongod_rs)
    assert theirs, "no line to compare"
    same(run(rust_mongo), theirs)


@pytest.mark.parametrize("sent", [None, "x", {"k": 1}], ids=str)
@pytest.mark.parametrize("own", [None, "y"], ids=str)
def test_a_getmore_is_profiled_with_its_cursors_comment(
    rust_mongo: Any, mongod: Any, sent: Any, own: str | None
) -> None:
    def comment(value: Any) -> dict[str, Any]:
        return {} if value is None else {"comment": value}

    def run(client: Any) -> Any:
        name = fresh("getmorecomment")
        db = client[name]
        db.c.insert_many([{"_id": n} for n in range(9)])
        db.command("profile", 2)
        try:
            with _raw(client) as send:
                opened = send({"find": "c", "batchSize": 2, **comment(sent)}, name)["cursor"]
                send({"getMore": opened["id"], "collection": "c", **comment(own)}, name)
            db.command("profile", 0)
            entry = db["system.profile"].find_one({"op": "getmore"})
        finally:
            client.drop_database(name)
        shown = [(k, v) for k, v in entry["command"].items() if k not in ("getMore", "$db")]
        return shown, entry["originatingCommand"].get("comment")

    same(run(rust_mongo), run(mongod))
