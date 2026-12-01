"""RM-418: a write made to `config.clusterParameters` directly.

mongod 8.2.11 (measured 2026-11-28 and 2026-12-01, a one-member replica set
and a standalone): its op observer reloads a cluster parameter as a write to
`config.clusterParameters` commits, so deleting the `querySettings` document
directly lifts a `reject: true` query setting at once. This server
(0.5.3-beta.199) read the query settings once and rejected the query (code
411) until the next start, and answered `$querySettings`, `serverStatus` and
`getClusterParameter` from the collection, where mongod answers them from
memory.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest
from bson import Timestamp

from tests.backlog.conftest import mongo_answer, rust_mongo_server

_Q = {"find": "a", "filter": {"x": 1}, "$db": "rm418"}


def _find_after_a_direct_delete(client: Any) -> Any:
    db = client["rm418"]
    db.drop_collection("a")
    db.a.insert_many([{"_id": i, "x": i} for i in range(5)])
    client.admin.command({"setQuerySettings": _Q, "settings": {"reject": True}})
    try:
        before = mongo_answer(lambda: list(db.a.find({"x": 1})))
        client["config"]["clusterParameters"].delete_many({"_id": "querySettings"})
        after = mongo_answer(lambda: list(db.a.find({"x": 1})))
    finally:
        for entry in list(client.admin.aggregate([{"$querySettings": {}}])):
            client.admin.command({"removeQuerySettings": entry["queryShapeHash"]})
    return before[:2], after


@pytest.mark.backlog_fixed("RM-418")
def test_a_direct_delete_of_the_query_settings_lifts_them(rust_mongo: Any, mongod_rs: Any) -> None:
    expected = _find_after_a_direct_delete(mongod_rs)
    assert expected == (("err", 411), ("ok", [{"_id": 1, "x": 1}])), expected
    assert _find_after_a_direct_delete(rust_mongo) == expected


def _state(client: Any) -> Any:
    """What the server's copy of the parameters gives each of its readers."""
    admin = client.admin
    return (
        mongo_answer(lambda: len(list(client["rm418"].a.find({"x": 1})))),
        [e["settings"] for e in admin.aggregate([{"$querySettings": {}}])],
        admin.command("serverStatus")["querySettings"],
        admin.command("getClusterParameter", "defaultMaxTimeMS")["clusterParameters"][0][
            "readOperations"
        ],
        sorted(d["_id"] for d in client.config.clusterParameters.find()),
    )


def _set(update: dict[str, Any], name: str = "querySettings") -> Callable[[Any], Any]:
    return lambda config: config.clusterParameters.update_one({"_id": name}, update)


def _rename_and_back(config: Any) -> None:
    config.clusterParameters.rename("other")
    config.other.rename("clusterParameters")


def _rename_in(config: Any) -> None:
    """A rename onto the (dropped) collection is not read."""
    rows = list(config.clusterParameters.find())
    config.other.insert_many(rows)
    config.clusterParameters.drop()
    config.other.rename("clusterParameters")


def _rename_over(config: Any) -> None:
    """A rename that replaces the collection drops it."""
    config.other.insert_many(list(config.clusterParameters.find()))
    config.other.rename("clusterParameters", dropTarget=True)


def _reinsert(config: Any) -> None:
    rows = list(config.clusterParameters.find({"_id": "querySettings"}))
    config.clusterParameters.delete_many({})
    config.clusterParameters.insert_many(rows)


def _replace_by_upsert(config: Any) -> None:
    row = config.clusterParameters.find_one_and_delete({"_id": "querySettings"})
    row["settingsArray"] = []
    config.clusterParameters.replace_one({"_id": "querySettings"}, row, upsert=True)


_WRITES: dict[str, Callable[[Any], Any]] = {
    "drop": lambda config: config.clusterParameters.drop(),
    "rename away": lambda config: config.clusterParameters.rename("other"),
    "rename and back": _rename_and_back,
    "rename in": _rename_in,
    "rename over": _rename_over,
    "reinsert": _reinsert,
    "replace by upsert": _replace_by_upsert,
    "find and delete": lambda config: config.clusterParameters.find_one_and_delete(
        {"_id": "querySettings"}
    ),
    "another setting": _set({"$set": {"settingsArray.0.settings": {"queryFramework": "classic"}}}),
    "no settings": _set({"$set": {"settingsArray": []}}),
    "an older time": _set({"$set": {"settingsArray": [], "clusterParameterTime": Timestamp(1, 1)}}),
    "no time": _set({"$set": {"settingsArray": []}, "$unset": {"clusterParameterTime": 1}}),
    "update many": lambda config: config.clusterParameters.update_many(
        {"_id": "defaultMaxTimeMS"}, {"$set": {"readOperations": 9}}
    ),
    "a parameter": _set({"$set": {"readOperations": 9}}, "defaultMaxTimeMS"),
    "a parameter, no time": _set(
        {"$set": {"readOperations": 9}, "$unset": {"clusterParameterTime": 1}}, "defaultMaxTimeMS"
    ),
}


def _states(client: Any) -> dict[str, Any]:
    db = client["rm418"]
    db.drop_collection("a")
    db.a.insert_one({"_id": 1, "x": 1})
    out = {}
    try:
        for name, write in _WRITES.items():
            client.config.drop_collection("clusterParameters")
            client.config.drop_collection("other")
            client.admin.command({"setQuerySettings": _Q, "settings": {"reject": True}})
            client.admin.command(
                {"setClusterParameter": {"defaultMaxTimeMS": {"readOperations": 7}}}
            )
            write(client.config)
            out[name] = _state(client)
    finally:
        client.config.drop_collection("clusterParameters")
        client.config.drop_collection("other")
    return out


@pytest.mark.backlog_fixed("RM-418")
def test_each_direct_write_changes_the_parameters_as_mongods_does(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    expected = _states(mongod_rs)
    assert expected["drop"][0] == ("ok", 1), expected["drop"]
    assert expected["rename away"][0][:2] == ("err", 411), expected["rename away"]
    got = _states(rust_mongo)
    for name, state in expected.items():
        assert got[name] == state, name


@pytest.mark.backlog_fixed("RM-418")
def test_a_start_ignores_a_parameter_without_a_time(tmp_path: Any) -> None:
    """mongod 8.2.11 (2026-12-01): a write that takes the times away changes
    nothing until the next start, which reads no parameter without one."""
    with rust_mongo_server(tmp_path) as client:
        client["rm418"].a.insert_one({"_id": 1, "x": 1})
        client.admin.command({"setQuerySettings": _Q, "settings": {"reject": True}})
        client.admin.command({"setClusterParameter": {"defaultMaxTimeMS": {"readOperations": 7}}})
        client.config.clusterParameters.update_many({}, {"$unset": {"clusterParameterTime": 1}})
        before = _state(client)
    assert (before[0][:2], before[3]) == (("err", 411), 7), before
    with rust_mongo_server(tmp_path) as client:
        after = _state(client)
    assert after == (
        ("ok", 1),
        [],
        {"count": 0, "size": 0, "rejectCount": 0},
        0,
        ["defaultMaxTimeMS", "querySettings"],
    )
