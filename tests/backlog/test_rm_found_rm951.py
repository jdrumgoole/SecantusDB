"""`$text` refusals and a find's parse order, found beside RM-951 (mongod
8.2.11, 2026-12-01)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer

_DB = "rm_found_rm951"
_TEXT = {"$text": {"$search": "a"}}
_MAKE: dict[str, dict] = {
    "plain": {},
    "view": {"viewOn": "plain", "pipeline": []},
    "gone_view": {"viewOn": "gone", "pipeline": []},
    "match_view": {"viewOn": "plain", "pipeline": [{"$match": {"x": 1}}]},
    "series": {"timeseries": {"timeField": "t"}},
}


def _answers(client: Any, commands: list[dict], *, run: bool = True) -> list:
    """Each command's refusal, or `"ok"`: its own with `run`, then its
    explain's. A write's error is its statement's."""
    client.drop_database(_DB)
    db = client[_DB]
    for name, options in _MAKE.items():
        db.create_collection(name, **options)
    db.plain.insert_many([{"_id": i, "x": i} for i in range(3)])

    def answer(command: dict) -> Any:
        reply = db.command(command)
        return [(e["code"], e["errmsg"]) for e in reply.get("writeErrors", [])] or "ok"

    out = []
    try:
        for command in commands:
            if run:
                out.append(mongo_answer(lambda c=command: answer(c)))
            explain = {"explain": command, "verbosity": "queryPlanner"}
            out.append(mongo_answer(lambda c=explain: answer(c)))
    finally:
        client.drop_database(_DB)
    return out


def _reads(coll: str, text: dict) -> list[dict]:
    return [
        {"find": coll, "filter": text},
        {"find": coll, "filter": text, "tailable": True},
        {"find": coll, "filter": text, "min": {"x": 1}},
        {"find": coll, "filter": {"$and": [{"x": 1}, text]}},
        {"distinct": coll, "key": "x", "query": text},
        {"count": coll, "query": text},
        {"aggregate": coll, "pipeline": [{"$match": text}], "cursor": {}},
    ]


def _deletes(coll: str, text: dict) -> list[dict]:
    return [
        {"delete": coll, "deletes": [{"q": text, "limit": 1}]},
        {"delete": coll, "deletes": [{"q": text, "limit": 0}]},
        {"findAndModify": coll, "query": text, "remove": True},
    ]


@pytest.mark.backlog_fixed("RM-1013")
@pytest.mark.parametrize("coll", ["view", "gone_view", "match_view", "series"])
def test_a_text_command_of_a_resolved_namespace_is_refused_as_mongods(
    rust_mongo: Any, mongod: Any, coll: str
) -> None:
    """mongod's `find` and `distinct` name the view or the time-series
    collection as missing, and its `count` and `aggregate` are refused over
    what it resolves to: 27 naming a collection that is not there, or 17313
    behind other stages. A time-series delete is 2. This server answered
    each with a collection's 27."""
    commands = _reads(coll, _TEXT) + (_deletes(coll, _TEXT) if coll == "series" else [])
    want = _answers(mongod, commands)
    assert ("ok", "ok") not in want, want
    assert _answers(rust_mongo, commands) == want


@pytest.mark.backlog_fixed("RM-1014")
@pytest.mark.parametrize("coll", ["plain", "gone"])
def test_explain_of_a_text_count_or_write_is_refused(
    rust_mongo: Any, mongod: Any, coll: str
) -> None:
    """mongod's explain refuses them (27), but for a `count` of a collection
    that does not exist; this server's answered a plan."""
    commands = [
        {"count": coll, "query": _TEXT},
        *_deletes(coll, _TEXT),
        {"update": coll, "updates": [{"q": _TEXT, "u": {"$set": {"z": 1}}}]},
        {"update": coll, "updates": [{"q": _TEXT, "u": {"$set": {"z": 1}}, "multi": True}]},
        {"findAndModify": coll, "query": _TEXT, "update": {"$set": {"z": 1}}},
    ]
    want = _answers(mongod, commands, run=False)
    assert all(a[:2] == ("err", 27) for a in want[1:]), want
    assert _answers(rust_mongo, commands, run=False) == want


@pytest.mark.backlog_fixed("RM-1015")
@pytest.mark.parametrize("coll", ["plain", "gone", "view", "series"])
def test_a_find_is_parsed_in_mongods_order(rust_mongo: Any, mongod: Any, coll: str) -> None:
    """mongod checks a `$natural` hint, then the `let`, the filter (a
    `$text` included), the projection and the sort. This server checked the
    sort first, the hint last, and a `$text` after the projection; its
    explain did not check a `count`'s `$natural` hint."""
    sort = {"sort": {"x": 5}}
    projection = {"projection": {"a": 1, "b": 0}}
    natural = {"hint": {"$natural": 2}}
    bad_let = {"let": {"1a": 1}}
    expr = {"filter": {"$expr": {"$foo": 1}}}
    asked: list[dict] = [
        {**sort, **expr},
        {**sort, **projection},
        {**sort, **bad_let},
        {**natural, **sort},
        {**natural, **expr},
        {**natural, **projection},
        {**natural, **bad_let},
        {**natural, "filter": _TEXT},
        {**sort, "filter": _TEXT},
        {**projection, "filter": _TEXT},
        {"filter": {**_TEXT, "x": {"$near": [0, 0]}}, "tailable": True},
    ]
    commands: list[dict] = [{"find": coll, **a} for a in asked]
    commands.append({"count": coll, "query": {"$expr": {"$foo": 1}}, **natural})
    commands.append({"count": coll, "query": _TEXT, **natural})
    # mongod explains this one of a view or a time-series collection.
    commands.append({"count": coll, "query": {"x": 1}, **natural})
    want = _answers(mongod, commands)
    assert ("ok", "ok") not in want[:-1], want
    assert _answers(rust_mongo, commands) == want


@pytest.mark.backlog_fixed("RM-1016")
def test_a_text_expression_is_parsed_in_its_place(rust_mongo: Any, mongod: Any) -> None:
    """mongod parsed the `$text` itself (4, 2), refused it (27) ahead of a
    fault after it, and refused a hinted `count` of a view (2); this server
    answered 27 for each, or the fault after it."""
    commands: list[dict] = [
        {"find": "plain", "filter": {"$text": {}}},
        {"find": "plain", "filter": {"$text": 1}},
        {"find": "plain", "filter": {**_TEXT, "a": {"$foo": 1}}},
        {"find": "plain", "filter": {**_TEXT, "$expr": {"$foo": 1}}},
        {"find": "plain", "filter": _TEXT, "sort": {"$natural": 1}, "hint": "nope"},
        {"count": "gone", "query": {"$text": {}}},
        {"count": "view", "query": _TEXT, "hint": "nope"},
    ]
    want = _answers(mongod, commands)
    assert "ok" not in str(want), want
    assert _answers(rust_mongo, commands) == want


@pytest.mark.backlog_fixed("RM-1017")
def test_explain_of_a_time_series_update_is_refused(rust_mongo: Any, mongod: Any) -> None:
    """mongod's explain refused it with the update's own 72; this server explained it."""
    commands: list[dict] = [
        {"update": "series", "updates": [{"q": {}, "u": {"$set": {"z": 1}}, "multi": multi}]}
        for multi in (False, True)
    ]
    want = _answers(mongod, commands, run=False)
    assert all(a[:2] == ("err", 72) for a in want), want
    assert _answers(rust_mongo, commands, run=False) == want


@pytest.mark.backlog_fixed("RM-1016")
def test_a_text_argument_is_parsed_as_mongods(rust_mongo: Any, mongod: Any) -> None:
    """mongod checks `$search`, then each option's type, then a field it does
    not know; a fault ahead of the `$text` comes first, in `$and` too. A
    `count` with a hint is refused (2) of a view or no collection, not with
    an empty hint, and not of a collection."""
    filters: list[dict] = [
        {"$text": {"$search": 1}},
        {"$text": {"$search": None}},
        {"$text": {"$search": "a", "zz": 1}},
        {"$text": {"zz": 1, "$search": "a", "$language": 1}},
        {"$text": {"$search": "a", "$diacriticSensitive": 1, "$caseSensitive": 1}},
        {"$text": {"$search": "a", "$diacriticSensitive": "x"}},
        {"$text": {"$language": 1}},
        {"$text": None},
        {"a": {"$foo": 1}, **_TEXT},
        {"$and": [{"x": 1}, {"a": {"$foo": 1}}, _TEXT]},
        {"$and": [{"x": 1}, _TEXT, {"a": {"$foo": 1}}]},
    ]
    commands: list[dict] = [{"find": "plain", "filter": f} for f in filters]
    for coll in ("plain", "gone", "view"):
        for hint in ("nope", {}, {"x": 1}):
            commands.append({"count": coll, "query": _TEXT, "hint": hint})
        commands.append({"count": coll, "query": {"$text": {}}, "hint": "nope"})
    want = _answers(mongod, commands)
    # A count of no collection with an empty hint counts 0.
    assert ("ok", "ok") not in want[: len(filters)], want
    assert _answers(rust_mongo, commands) == want
