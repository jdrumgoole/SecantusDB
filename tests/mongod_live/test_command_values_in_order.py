"""What is inside a command's field is looked at with the field: a bad value in
it is reported ahead of anything wrong in a field sent after it. Each command is
compared with mongod (measured 8.2.11, 2027-01-01) alone, with an unknown field
after and before it, and with a bad ``maxTimeMS`` after it."""

from __future__ import annotations

from typing import Any

import pytest
from bson import Int64, Timestamp

from tests.mongod_live.conftest import same
from tests.mongod_live.test_command_options import _code_only, _collections, _compare

HINT = {"hint": 1}
SET_ONE = {"q": {"a": 99}, "u": {"$set": {"b": 1}}}
DELETE_ONE = {"q": {"a": 99}, "limit": 1}
LATE = "lastKnownCommittedOpTime"

# The command, the database it runs on, the field and its bad values.
VALUES: dict[str, tuple[dict[str, Any], str, str, list[Any]]] = {
    "setDefaultRWConcern read": (
        {"setDefaultRWConcern": 1},
        "admin",
        "defaultReadConcern",
        [1, {"level": "x"}, {"level": 1}, {"zz": 1}, {"level": "snapshot"}],
    ),
    "setDefaultRWConcern write": (
        {"setDefaultRWConcern": 1},
        "admin",
        "defaultWriteConcern",
        [1, {"w": True}, {"w": 1, "zz": 1}, {"w": 1, "j": True, "fsync": True}, {"j": True}],
    ),
    "create timeseries": (
        {"create": "new"},
        "opts",
        "timeseries",
        [
            1,
            {},
            {"timeField": 1},
            {"timeField": "t", "zz": 1},
            {"timeField": "t", "granularity": 1},
        ],
    ),
    "create clusteredIndex": (
        {"create": "new"},
        "opts",
        "clusteredIndex",
        ["x", {}, {"key": 1}, {"key": {"_id": 1}}, {"key": {"_id": 1}, "unique": True, "zz": 1}],
    ),
    "create clusteredIndex legacy": (
        {"create": "new"},
        "opts",
        "clusteredIndex",
        [None, [], 1, 1.5, True],
    ),
    "create images": (
        {"create": "new"},
        "opts",
        "changeStreamPreAndPostImages",
        [1, {}, {"enabled": "x"}, {"enabled": None}, {"zz": 1}],
    ),
    "create temp": ({"create": "new"}, "opts", "temp", [1, "x"]),
    "createSearchIndexes": (
        {"createSearchIndexes": "c"},
        "opts",
        "indexes",
        [1, [1], [{}], [{"definition": 1}], [{"definition": {}, "zz": 1}]],
    ),
    "dropConnections": (
        {"dropConnections": 1},
        "admin",
        "hostAndPort",
        [1, [1], ["a:b"], ["a:99999"], [":1"], ["a:1:2"]],
    ),
    "profile": ({"profile": 0}, "opts", "filter", [1, "x"]),
    "find hint": ({"find": "c"}, "opts", "hint", [1]),
    "aggregate hint": ({"aggregate": "c", "pipeline": [], "cursor": {}}, "opts", "hint", [1]),
    "count hint": ({"count": "c"}, "opts", "hint", [1]),
    "count limit": ({"count": "c"}, "opts", "limit", ["x"]),
    "update": (
        {"update": "c"},
        "opts",
        "updates",
        [[{"q": {}, "u": 1}], [{**SET_ONE, **HINT}], [{**SET_ONE, "sort": 1}]],
    ),
    "delete": (
        {"delete": "c"},
        "opts",
        "deletes",
        [[{"q": {"a": 99}, "limit": 2}], [{**DELETE_ONE, **HINT}]],
    ),
    "findAndModify": (
        {"findAndModify": "c", "query": {"a": 99}, "remove": True},
        "opts",
        "update",
        [1, [1], "x"],
    ),
    "bulkWrite": (
        {"bulkWrite": 1, "nsInfo": [{"ns": "opts.c"}]},
        "admin",
        "ops",
        [[{}], [{"zz": 1}], [{"update": 0, "filter": {}, "updateMods": 1}]],
    ),
    "collMod view": ({"collMod": "c"}, "opts", "viewOn", [""]),
    "collMod pipeline": ({"collMod": "c"}, "opts", "pipeline", [[1]]),
    "getMore": (
        {"getMore": Int64(5), "collection": "c"},
        "opts",
        LATE,
        [1, None, {}, {"ts": 1}, {"ts": Timestamp(1, 1), "t": "x"}],
    ),
    "createUser": (
        {"createUser": "u", "pwd": "p"},
        "opts",
        "roles",
        [[1], [{}], [{"role": 1}]],
    ),
    "createRole": ({"createRole": "r", "roles": []}, "opts", "privileges", [[{}], [{"zz": 1}]]),
}


@pytest.mark.parametrize("case", VALUES)
def test_a_value_is_looked_at_with_its_field(rust_mongo: Any, mongod_rs: Any, case: str) -> None:
    command, db, field, values = VALUES[case]
    commands = []
    for value in values:
        # Last, unless nothing is wrong with it until the command runs.
        commands += [
            ({**command, field: value}, db),
            ({**command, field: value, "bogus": 1}, db),
            ({**command, "bogus": 1, field: value}, db),
            ({**command, field: value, "maxTimeMS": -1}, db),
        ]
    _compare(rust_mongo, mongod_rs, commands)


def test_an_index_that_is_not_to_be_clustered(rust_mongo: Any, mongod_rs: Any) -> None:
    """``clusteredIndex: false`` asks for an ordinary collection."""

    def run(client: Any) -> list[Any]:
        out: list[Any] = []
        others: list[dict[str, Any]] = [
            {},
            {"expireAfterSeconds": 5},
            {"timeseries": {"timeField": "t"}},
            {"capped": True, "size": 100},
        ]
        with _collections(client) as send:
            for value in (False, 0):
                for other in others:
                    out.append(send({"create": "new", "clusteredIndex": value, **other}))
                    found = list(client.opts.list_collections(filter={"name": "new"}))
                    out.append([(c["options"], c["idIndex"]) for c in found])
                    client.opts.drop_collection("new")
        return [_code_only(reply) for reply in out]

    same(run(rust_mongo), run(mongod_rs))


def _outcome(reply: Any) -> Any:
    return reply if isinstance(reply, list) else reply.get("writeErrors", "ok")


LETS: list[Any] = [
    {name: 1}
    for name in ("A", "", "_a", "1a", "é", "a b", "a.b", "a-b", "$a", "CURRENT", "ROOT", "NOW")
] + [
    {"a": "$x", "B": 1},
    {"B": 1, "a": "$x"},
    {"a": {"$zz": 1}},
    {"a": {"$divide": [1, 0]}},
    {"a": "$$zz"},
    {"a": "$$"},
    {"a": "$$ROOT"},
    {"a": "$$NOW"},
    {"a": "$$USER_ROLES"},
    {"a": {"$getField": "x"}},
    {"a": {"$literal": "$x"}},
    {"a": 1, "b": "$$a"},
]


@pytest.mark.parametrize(
    "command",
    [
        {"find": "c"},
        {"aggregate": "c", "pipeline": [], "cursor": {}},
        {"update": "c", "updates": [SET_ONE]},
        {"delete": "c", "deletes": [DELETE_ONE]},
        {"findAndModify": "c", "query": {"a": 99}, "remove": True},
    ],
    ids=lambda c: next(iter(c)),
)
def test_what_a_let_may_name_and_hold(
    rust_mongo: Any, mongod_rs: Any, command: dict[str, Any]
) -> None:
    _compare(rust_mongo, mongod_rs, [{**command, "let": let} for let in LETS], _outcome)


def test_an_aggregates_let_is_read_before_what_its_stages_hold(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    pipelines: list[Any] = [
        [{"$zz": 1}],
        [{"$project": {"a": {"$zz": 1}}}],
        [{"$match": {"$zz": 1}}],
        [{"$limit": -1}],
        [{"$project": {"a": "$$q"}}],
        [{"$merge": {}}],
        [{"$graphLookup": {}}],
    ]
    options: list[dict[str, Any]] = [
        {"let": {"A": 1}},
        {"collation": {"locale": "zz"}},
        {"let": {"A": 1}, "collation": {"locale": "zz"}},
        {"let": {"A": 1}, "hint": "nope"},
    ]
    _compare(
        rust_mongo,
        mongod_rs,
        [
            {"aggregate": name, "pipeline": pipeline, "cursor": {}, **option}
            for name in ("c", "v", "missing", 1)
            for pipeline in pipelines
            for option in options
        ],
    )


def test_a_coll_mod_that_changes_nothing_of_an_index(rust_mongo: Any, mongod_rs: Any) -> None:
    indexes: list[dict[str, Any]] = [
        {"name": "x"},
        {"name": "x", "hidden": True},
        {"name": "x", "keyPattern": {"a": 1}},
        {"hidden": True},
        {},
    ]
    _compare(
        rust_mongo,
        mongod_rs,
        [{"collMod": name, "index": index} for name in ("c", "v") for index in indexes],
    )
