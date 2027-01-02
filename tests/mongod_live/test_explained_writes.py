"""What an explained write is refused, and a `findAndModify` its projection,
against mongod (measured 8.2.11, 2027-01-02). An explained `update`, `delete`
or `findAndModify` is read as strictly as one that runs; a projection is read
only when the collection is there."""

from __future__ import annotations

from datetime import datetime
from typing import Any

import pytest

from tests.backlog.opdebug import fresh

from .conftest import same as _same
from .test_command_options import _raw
from .test_refused_write_lines import QUERIES, SERIES, SET, UPDATES

MORE: dict[str, dict[str, Any]] = {
    "many replaced": {"q": {}, "u": {"z": 1}, "multi": True},
    "constants": {"q": {}, "u": SET, "c": {"k": 1}},
}
PROJECTIONS: dict[str, dict[str, Any]] = {
    "mixed": {"a": 1, "b": 0},
    "expression": {"a": {"$foo": 1}},
    "positional": {"a.$": 1},
    "name": {"$x": 1},
    "variable": {"a": "$$zz"},
    "slice": {"a": {"$slice": "x"}},
    "elemMatch": {"a": {"$elemMatch": 1}},
    "path": {"a..b": 1},
    "collision": {"a": 1, "a.b": 1},
}
WRITES: dict[str, dict[str, Any]] = {
    "remove": {"remove": True},
    "update": {"update": SET},
    "new": {"update": SET, "new": True},
    "upsert": {"update": SET, "upsert": True},
}


def _find_and_modify(coll: str, statement: dict[str, Any]) -> dict[str, Any]:
    kept = ("hint", "sort", "arrayFilters", "collation", "upsert")
    rest = {k: statement[k] for k in kept if k in statement}
    command = {"findAndModify": coll, "query": statement["q"]}
    return {**command, "update": statement.get("u", SET), **rest}


def _explained() -> dict[str, dict[str, Any]]:
    out: dict[str, dict[str, Any]] = {}
    for coll in ("p", "missing"):
        for name, given in (QUERIES | UPDATES | MORE).items():
            for upsert in (False, True):
                s = {"u": SET, **given, **({"upsert": True} if upsert else {})}
                of = f"{coll} {name} {upsert}"
                out[f"update {of}"] = {"update": coll, "updates": [s]}
                if name not in MORE:
                    out[f"findAndModify {of}"] = _find_and_modify(coll, s)
        for name, given in QUERIES.items():
            out[f"delete {coll} {name}"] = {"delete": coll, "deletes": [{**given, "limit": 1}]}
    for name, given in SERIES.items():
        out[f"series {name}"] = {"update": "ts", "updates": [given]}
    options: list[dict[str, Any]] = [
        {},
        {"update": {}, "remove": True},
        {"remove": True, "new": True},
        {"remove": True, "upsert": True},
        {"remove": True, "arrayFilters": [{"a": 1}]},
        {"update": [], "arrayFilters": [{"a": 1}]},
    ]
    for n, extra in enumerate(options):
        out[f"options {n}"] = {"findAndModify": "p", "query": {"q": 1}, **extra}
    return out


def _fill(db: Any) -> None:
    db.p.insert_many([{"_id": i, "meta": i, "t": 1, "s": "x", "a": 1, "q": 1} for i in range(5)])
    db.p.create_index([("meta", 1), ("t", 1)])


def _answer(reply: Any, name: str) -> Any:
    return str(reply).replace(name, "DB") if isinstance(reply, list) else "answered"


def _compare(ours: dict[str, Any], theirs: dict[str, Any]) -> None:
    differ = [k for k in theirs if ours.get(k) != theirs[k]]
    _same({k: ours.get(k) for k in differ}, {k: theirs[k] for k in differ})


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
def test_what_an_explained_write_is_refused(rust_mongo: Any, mongod: Any, verbosity: str) -> None:
    def run(client: Any) -> dict[str, Any]:
        name = fresh("explainedwrites")
        db = client[name]
        _fill(db)
        db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
        db.ts.insert_one({"t": datetime(2026, 1, 1), "m": 1})
        try:
            with _raw(client) as send:
                return {
                    k: _answer(send({"explain": command, "verbosity": verbosity}, name), name)
                    for k, command in _explained().items()
                }
        finally:
            client.drop_database(name)

    theirs = run(mongod)
    assert sum(a != "answered" for a in theirs.values()) > 100, "too few refused to compare"
    _compare(run(rust_mongo), theirs)


@pytest.mark.parametrize("explained", [False, True], ids=["run", "explained"])
def test_a_projection_is_read_when_the_collection_is_there(
    rust_mongo: Any, mongod: Any, explained: bool
) -> None:
    def run(client: Any) -> dict[str, Any]:
        out: dict[str, Any] = {}
        name = fresh("projections")
        db = client[name]
        try:
            with _raw(client) as send:
                for write, options in WRITES.items():
                    _fill(db)
                    for of, fields in PROJECTIONS.items():
                        # Of its own: an upsert makes its collection.
                        for coll in ("p", f"missing_{write}_{of}"):
                            command: dict[str, Any] = {
                                "findAndModify": coll,
                                "query": {"q": 1},
                                "fields": fields,
                                **options,
                            }
                            if explained:
                                command = {"explain": command}
                            reply = send(command, name)
                            out[f"{write} {of} {coll}"] = _answer(reply, name)
                    client.drop_database(name)
                gone = {"findAndModify": "p", "query": {}, "remove": True}
                out["no database"] = _answer(send({"explain": gone}, name), name)
        finally:
            client.drop_database(name)
        return out

    theirs = run(mongod)
    assert len(set(theirs.values())) > 8, "too few refused to compare"
    _compare(run(rust_mongo), theirs)
