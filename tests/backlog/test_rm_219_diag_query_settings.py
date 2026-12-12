"""RM-219's last commands against mongod 8.2: `getDiagnosticData`, and the
query settings (`setQuerySettings`, `removeQuerySettings`, `$querySettings`).

Each test asks a one-member mongod replica set (`mongod_rs`) live and asserts
the Rust server answers the same, reduced to what the test is about.
"""

from __future__ import annotations

import os
import re
import signal
import socket
import time
from typing import Any

import bson
import pymongo
import pytest

from tests.backlog.conftest import OS, only_on, rust_mongo_server, stop_process
from tests.backlog.test_rm_057_084 import mongod_rs  # noqa: F401 - fixture

# --------------------------------------------------- getDiagnosticData --


def _latest_sample(client: Any) -> dict:
    """A sample taken after this call began: the one answered first may
    predate the fixture's set initiation."""
    first = client.admin.command("getDiagnosticData")["data"]
    deadline = time.monotonic() + 10
    while True:
        data = client.admin.command("getDiagnosticData")["data"]
        if data and data.get("start") != first.get("start"):
            return data
        assert time.monotonic() < deadline, "no new FTDC sample within 10 s"
        time.sleep(0.05)


def _sample_shape(client: Any) -> dict:
    data = _latest_sample(client)
    collectors = {k: v for k, v in data.items() if isinstance(v, dict)}
    return {
        "keys": list(data),
        "stamped": {k: (next(iter(v)), list(v)[-1]) for k, v in collectors.items()},
        "set": data["replSetGetStatus"].get("ok"),
        "process": data["serverStatus"].get("process"),
    }


@pytest.mark.backlog_fixed("RM-219")
def test_get_diagnostic_data_samples_mongods_collectors(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """A set member's sample is `start`, `replSetGetStatus`, the three
    `$collStats` collectors, `serverStatus` and `end`, each collector stamped
    with its own `start` and `end` -- on each OS, as its mongod samples: on
    Linux mongod adds `systemMetrics`, which RM-424's test compares."""
    ours, theirs = _sample_shape(rust_mongo), _sample_shape(mongod_rs)
    if OS == "linux":
        for shape in (ours, theirs):
            shape["keys"] = [k for k in shape["keys"] if k != "systemMetrics"]
            shape["stamped"].pop("systemMetrics", None)
    assert ours == theirs


@pytest.mark.backlog_fixed("RM-424")
def test_linux_diagnostic_data_samples_system_metrics(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """On Linux mongod 8.2's diagnostic sample carries a `systemMetrics`
    collector (the machine's CPU, memory and disk counters from `/proc`),
    stamped with its own `start` and `end`, just before `end` (CI,
    2026-11-08). This server's had none; it now reads the same `/proc`
    files. macOS mongod has no such collector."""
    only_on("linux", why="macOS mongod samples no systemMetrics")

    def system_metrics(client: Any) -> tuple:
        shape = _sample_shape(client)
        return ("systemMetrics" in shape["keys"], shape["stamped"].get("systemMetrics"))

    assert system_metrics(rust_mongo) == system_metrics(mongod_rs)


def _refreshes_by_period(client: Any) -> tuple:
    """Whether a call answers the kept sample (two calls in a row agree at
    least once) and whether a later period brings a later one."""
    first = _latest_sample(client)
    repeated = False
    deadline = time.monotonic() + 5
    later = first
    while time.monotonic() < deadline and (not repeated or later["start"] == first["start"]):
        a = client.admin.command("getDiagnosticData")["data"]
        b = client.admin.command("getDiagnosticData")["data"]
        repeated = repeated or a == b
        later = b
        time.sleep(0.05)
    return repeated, later["start"] > first["start"]


@pytest.mark.backlog_fixed("RM-219")
def test_get_diagnostic_data_answers_the_latest_periodic_sample(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod answers the sample its collector last took, not a fresh one,
    and takes one every `diagnosticDataCollectionPeriodMillis` (1000)."""
    assert _refreshes_by_period(rust_mongo) == _refreshes_by_period(mongod_rs) == (True, True)


# ------------------------------------------------------ query settings --

Q = {"find": "a", "filter": {"x": 1}, "$db": "rm219q"}
NS = {"db": "rm219q", "coll": "a"}


def _reply(client: Any, cmd: dict, db: str = "admin") -> tuple:
    try:
        r = client[db].command(cmd)
    except pymongo.errors.OperationFailure as e:
        return ("err", e.code, e.details.get("errmsg"))
    return ("ok", {k: v for k, v in r.items() if k not in ("$clusterTime", "operationTime")})


def _clear(client: Any) -> None:
    """Remove every setting: they outlive a test on a module's server."""
    for e in list(client.admin.aggregate([{"$querySettings": {}}])):
        client.admin.command({"removeQuerySettings": e["queryShapeHash"]})


def _set(settings: Any, query: Any = None) -> dict:
    return {"setQuerySettings": Q if query is None else query, "settings": settings}


SET_CASES: list[tuple[str, dict]] = [
    ("no settings", {"setQuerySettings": Q}),
    ("settings not an object", _set(5)),
    ("empty settings", _set({})),
    ("unknown settings field", _set({"bogus": 1})),
    ("reject false only", _set({"reject": False})),
    ("reject not a bool", _set({"reject": 1})),
    ("comment only", _set({"comment": "x"})),
    ("framework unknown", _set({"queryFramework": "bogus"})),
    ("framework not a string", _set({"queryFramework": 1})),
    ("hints not an object", _set({"indexHints": 5})),
    ("hint without ns", _set({"indexHints": {"allowedIndexes": ["x_1"]}})),
    ("hint ns not an object", _set({"indexHints": {"ns": 5, "allowedIndexes": ["x"]}})),
    ("hint ns unknown field", _set({"indexHints": {"ns": dict(NS, q=1), "allowedIndexes": ["x"]}})),
    ("hint ns without db", _set({"indexHints": {"ns": {"coll": "a"}, "allowedIndexes": ["x"]}})),
    (
        "hint ns without coll",
        _set({"indexHints": {"ns": {"db": "rm219q"}, "allowedIndexes": ["x"]}}),
    ),
    ("hint without allowed", _set({"indexHints": {"ns": NS}})),
    ("allowed not an array", _set({"indexHints": {"ns": NS, "allowedIndexes": "x_1"}})),
    ("allowed bad element", _set({"indexHints": {"ns": NS, "allowedIndexes": [5]}})),
    (
        "hints twice for one collection",
        _set(
            {
                "indexHints": [
                    {"ns": NS, "allowedIndexes": ["x_1"]},
                    {"ns": NS, "allowedIndexes": ["y_1"]},
                ]
            }
        ),
    ),
    ("argument not a string or object", {"setQuerySettings": 5, "settings": {"reject": True}}),
    ("hash not hex", {"setQuerySettings": "xyz", "settings": {"reject": True}}),
    ("hash too short", {"setQuerySettings": "AB", "settings": {"reject": True}}),
    ("unknown command field", dict(_set({"reject": True}), foo=1)),
    ("not a read", _set({"reject": True}, {"insert": "a", "$db": "rm219q"})),
    ("no $db", _set({"reject": True}, {"find": "a", "filter": {}})),
    ("$db not a string", _set({"reject": True}, {"find": "a", "$db": 5})),
    ("collection not a string", _set({"reject": True}, {"find": 5, "$db": "rm219q"})),
    ("unknown find field", _set({"reject": True}, {"find": "a", "bogus": 1, "$db": "rm219q"})),
    (
        "unknown distinct field",
        _set({"reject": True}, {"distinct": "a", "key": "x", "zz": 1, "$db": "rm219q"}),
    ),
    (
        "unknown aggregate field",
        _set({"reject": True}, {"aggregate": "a", "pipeline": [], "zz": 1, "$db": "rm219q"}),
    ),
    (
        "unknown top-level operator",
        _set({"reject": True}, {"find": "a", "filter": {"$foo": 1}, "$db": "rm219q"}),
    ),
    ("internal database", _set({"reject": True}, {"find": "a", "filter": {}, "$db": "admin"})),
    (
        "system collection",
        _set({"reject": True}, {"find": "system.js", "filter": {}, "$db": "rm219q"}),
    ),
    (
        "IDHACK",
        _set(
            {"reject": True}, {"find": "a", "filter": {"_id": 1}, "sort": {"a": 1}, "$db": "rm219q"}
        ),
    ),
    (
        "IDHACK by $eq",
        _set({"reject": True}, {"find": "a", "filter": {"_id": {"$eq": 1}}, "$db": "rm219q"}),
    ),
    ("remove: hash not hex", {"removeQuerySettings": "xyz"}),
    ("remove: hash too short", {"removeQuerySettings": "AB"}),
    ("remove: unknown field", {"removeQuerySettings": "0" * 64, "foo": 1}),
    ("remove: unknown hash", {"removeQuerySettings": "0" * 64}),
    (
        "remove: IDHACK query",
        {"removeQuerySettings": {"find": "a", "filter": {"_id": 1}, "$db": "rm219q"}},
    ),
    ("on another database", ({"setQuerySettings": Q, "settings": {"reject": True}}, "rm219q")),
]


def _set_refusals(client: Any) -> list:
    client.drop_database("rm219q")
    _clear(client)
    out = []
    for name, cmd in SET_CASES:
        db = "admin"
        if isinstance(cmd, tuple):
            cmd, db = cmd
        out.append((name, _reply(client, cmd, db)))
    return out


@pytest.mark.backlog_fixed("RM-219")
def test_set_query_settings_refuses_as_mongod(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """Every argument mongod 8.2 refuses, with its code and message, and the
    ones it takes without a change (an unknown hash removed, an IDHACK query
    removed)."""
    assert _set_refusals(rust_mongo) == _set_refusals(mongod_rs)


def _settings_kept(client: Any) -> dict:
    client.drop_database("rm219q")
    _clear(client)
    hash_q = _reply(client, _set({"indexHints": {"ns": NS, "allowedIndexes": ["x_1"]}}))[1][
        "queryShapeHash"
    ]
    steps = [
        _set({"indexHints": {"ns": NS, "allowedIndexes": ["x_1"]}}),
        _set({"reject": True}),
        {"setQuerySettings": hash_q.lower(), "settings": {"comment": {"a": 1}}},
        _set({"queryFramework": "classic"}),
        _set({"reject": False}),
        _set(
            {
                "indexHints": [
                    {"ns": NS, "allowedIndexes": []},
                    {"ns": dict(NS, coll="b"), "allowedIndexes": [{"y": 1}, {"$natural": -1}]},
                ]
            }
        ),
        {"setQuerySettings": "AB" * 32, "settings": {"reject": True}},
        _set({"reject": True}, {"distinct": "a", "key": "x", "query": {"y": 2}, "$db": "rm219q"}),
        _set(
            {"reject": True},
            {"aggregate": "a", "pipeline": [{"$match": {"x": 2}}], "cursor": {}, "$db": "rm219q"},
        ),
        _set(
            {"reject": True},
            {"find": "a", "filter": {"x": 3}, "limit": 2, "comment": "c", "$db": "rm219q"},
        ),
    ]
    replies = [_reply(client, s) for s in steps]
    listed = sorted(
        client.admin.aggregate([{"$querySettings": {}}]), key=lambda e: e["queryShapeHash"]
    )
    status = client.admin.command("serverStatus")["querySettings"]
    row = client.config.clusterParameters.find_one({"_id": "querySettings"})
    stored = sorted(row["settingsArray"], key=lambda e: e["queryShapeHash"])
    removed = _reply(client, {"removeQuerySettings": "AB" * 32})
    after = client.admin.command("serverStatus")["querySettings"]
    return {
        "replies": replies,
        "listed": listed,
        "status": status,
        "stored": stored,
        "stamped": isinstance(row.get("clusterParameterTime"), bson.Timestamp),
        "removed": removed,
        "after": after,
    }


@pytest.mark.backlog_fixed("RM-219")
def test_query_settings_merge_and_are_kept_as_mongods(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """Each reply (`queryShapeHash`, `settings` in mongod's order,
    `representativeQuery`), the merging of a second set for one shape, the
    `$querySettings` list, `serverStatus.querySettings` and the cluster
    parameter document that keeps them."""
    assert _settings_kept(rust_mongo) == _settings_kept(mongod_rs)


def _winning(client: Any, cmd: dict) -> tuple:
    e = client.rm219p.command("explain", cmd, verbosity="queryPlanner")
    qp = e["queryPlanner"] if "queryPlanner" in e else e["stages"][0]["$cursor"]["queryPlanner"]
    w = qp["winningPlan"]
    w = w.get("queryPlan", w)

    def stage(p: dict) -> str:
        child = p.get("inputStage")
        name = p["stage"]
        if "indexName" in p:
            name += ":" + p["indexName"]
        if p["stage"] == "COLLSCAN":
            name += ":" + p["direction"]
        return name + (f"<{stage(child)}>" if child else "")

    return stage(w), qp.get("querySettings"), qp.get("indexFilterSet")


def _settings_applied(client: Any) -> dict:
    client.drop_database("rm219p")
    _clear(client)
    db = client.rm219p
    db.a.insert_many([{"_id": i, "x": i, "y": i} for i in range(50)])
    db.a.create_index("x")
    db.a.create_index("y")
    ns = {"db": "rm219p", "coll": "a"}
    find = {"find": "a", "filter": {"x": 3, "y": 3}}
    only_x = {"find": "a", "filter": {"x": 3}}

    def hints(query: dict, *allowed: Any) -> None:
        client.admin.command(
            {
                "setQuerySettings": dict(query, **{"$db": "rm219p"}),
                "settings": {"indexHints": {"ns": ns, "allowedIndexes": list(allowed)}},
            }
        )

    out: dict = {"before": _winning(client, find)}
    hints(find, "y_1")
    out["y_1"] = _winning(client, find)
    out["y_1, another literal"] = _winning(client, {"find": "a", "filter": {"x": 9, "y": 10}})
    out["y_1 over a hint"] = _winning(client, dict(find, hint="x_1"))
    out["y_1 rows"] = db.command(find)["cursor"]["firstBatch"]
    hints(find, "nonexistent")
    out["no such index"] = _winning(client, find)
    hints(find, {"$natural": 1})
    out["$natural"] = _winning(client, find)
    hints(find, {"$natural": -1}, {"x": 1})
    out["$natural and x"] = _winning(client, find)
    hints(only_x, "y_1")
    out["an index that cannot serve it"] = _winning(client, only_x)
    hints(only_x, {"$natural": -1})
    out["$natural backward"] = _winning(client, only_x)
    hints(only_x, "y_1", {"$natural": 1})
    out["an unusable index and $natural"] = _winning(client, only_x)
    db.command({"planCacheSetFilter": "a", "query": {"x": 1, "y": 1}, "indexes": ["x_1"]})
    client.admin.command(
        {
            "setQuerySettings": dict(find, **{"$db": "rm219p"}),
            "settings": {"comment": "c", "queryFramework": "classic"},
        }
    )
    out["index filter under settings"] = _winning(client, find)
    client.admin.command(
        {"setQuerySettings": dict(find, **{"$db": "rm219p"}), "settings": {"reject": True}}
    )
    out["rejected"] = _reply(client, find, "rm219p")
    out["rejected explain"] = _winning(client, find)
    out["another shape runs"] = _reply(
        client, {"find": "a", "filter": {"x": 3}, "limit": 1}, "rm219p"
    )[0]
    distinct = {"distinct": "a", "key": "x", "query": {"y": {"$gt": 1}}}
    agg = {"aggregate": "a", "pipeline": [{"$match": {"y": 4}}], "cursor": {}}
    for cmd in (distinct, agg):
        client.admin.command(
            {"setQuerySettings": dict(cmd, **{"$db": "rm219p"}), "settings": {"reject": True}}
        )
    out["distinct rejected"] = _reply(client, distinct, "rm219p")
    out["aggregate rejected"] = _reply(client, agg, "rm219p")
    client.admin.command({"removeQuerySettings": dict(find, **{"$db": "rm219p"})})
    out["removed"] = _winning(client, find)
    return out


@pytest.mark.backlog_fixed("RM-219")
def test_query_settings_apply_to_the_reads_of_their_shape(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """A read of a shape with settings plans over its allowed indexes
    (`$natural` the scan, in its direction; nothing usable: as without
    hints), ignores its own `hint` and the index filters, says so in its
    `explain`, and is refused with 411 under `reject: true`."""
    assert _settings_applied(rust_mongo) == _settings_applied(mongod_rs)


def _stage_refusals(client: Any) -> list:
    cases = [
        ("not an object", {"aggregate": 1, "pipeline": [{"$querySettings": 1}], "cursor": {}}),
        (
            "unknown option",
            {"aggregate": 1, "pipeline": [{"$querySettings": {"foo": 1}}], "cursor": {}},
        ),
        ("on a collection", {"aggregate": "x", "pipeline": [{"$querySettings": {}}], "cursor": {}}),
        (
            "not first",
            {"aggregate": 1, "pipeline": [{"$match": {}}, {"$querySettings": {}}], "cursor": {}},
        ),
    ]
    return [(name, _reply(client, cmd)) for name, cmd in cases]


@pytest.mark.backlog_fixed("RM-219")
def test_query_settings_stage_refuses_as_mongod(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """`$querySettings` takes `{showDebugQueryShape}` and runs first in an
    `{aggregate: 1}`."""
    assert _stage_refusals(rust_mongo) == _stage_refusals(mongod_rs)


# ------------------------------------------- found while working RM-219 --


def _ftdc_parameters(client: Any) -> tuple:
    def get(name: str) -> Any:
        try:
            return client.admin.command({"getParameter": 1, name: 1})[name]
        except pymongo.errors.OperationFailure as e:
            return ("err", e.code)

    return (
        get("diagnosticDataCollectionEnabled"),
        get("diagnosticDataCollectionPeriodMillis"),
        "transportLayerStats" in _latest_sample(client),
    )


@pytest.mark.backlog_fixed("RM-417")
def test_ftdc_parameters_and_transport_collector(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod reports `diagnosticDataCollectionEnabled` (true) and
    `diagnosticDataCollectionPeriodMillis` (1000), and its sample carries a
    `transportLayerStats` collector. This server knew neither parameter and
    had no such collector."""
    assert _ftdc_parameters(rust_mongo) == _ftdc_parameters(mongod_rs)


def _transport_layer_stats(client: Any) -> tuple:
    stats = _latest_sample(client)["transportLayerStats"]
    port = client.address[1]
    return (
        list(stats),
        # mongod also listens on its Unix domain socket (RM-417).
        [d for d in stats["listenerSocketBacklogQueueDepths"] if not next(iter(d)).startswith("/")],
        type(stats["connsDiscardedDueToClientDisconnect"]),
        port,
    )


@pytest.mark.backlog_fixed("RM-417")
def test_transport_layer_stats_name_the_tcp_listener(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11's `transportLayerStats` is stamped `start` / `end`
    around each listener's backlog depth, keyed `host:port` (0 on macOS,
    where mongod does not measure it), and the connections discarded for a
    client that left."""
    ours, theirs = _transport_layer_stats(rust_mongo), _transport_layer_stats(mongod_rs)
    for shape in (ours, theirs):
        port = shape[3]
        assert shape[1] == [{f"127.0.0.1:{port}": 0}], shape
    assert (ours[0], ours[2]) == (theirs[0], theirs[2])


def _period_takes_effect(client: Any) -> tuple:
    def set_period(ms: int) -> Any:
        return client.admin.command({"setParameter": 1, "diagnosticDataCollectionPeriodMillis": ms})

    def start() -> Any:
        return client.admin.command("getDiagnosticData")["data"].get("start")

    try:
        # Both servers sample on the wall clock's multiples of the period
        # (`FTDCUtil::roundTime`), so a 60 s period samples at the next whole
        # minute: a window that crosses one sees a sample there and reads as
        # not holding (both servers, 2 of 6 concurrent runs, 2026-11-10).
        # Start clear of it: the windows below take up to 3.6 s.
        to_minute = 60 - time.time() % 60
        if to_minute < 5:
            time.sleep(to_minute + 0.2)
        set_period(60_000)
        # The collector is part-way through a wait for its next 1 s tick and
        # samples once more when that ends, which on a loaded CI runner came
        # after a fixed 1.2 s settle (PG snapshot #2664). So look for a quiet
        # 1.2 s in up to three: a server still sampling every second has
        # none, one that took the new period has every one after that tick.
        held = False
        for _ in range(3):
            before = start()
            time.sleep(1.2)
            if start() == before:
                held = True
                break
        before = start()
        set_period(200)
        deadline = time.monotonic() + 3
        while start() == before:
            assert time.monotonic() < deadline, "the new period took no effect within 3 s"
            time.sleep(0.02)
        client.admin.command({"setParameter": 1, "diagnosticDataCollectionEnabled": False})
        time.sleep(0.5)
        stopped = start()
        time.sleep(0.6)
        off = start() == stopped and stopped is not None
    finally:
        set_period(1000)
        client.admin.command({"setParameter": 1, "diagnosticDataCollectionEnabled": True})
    return held, off


@pytest.mark.backlog_fixed("RM-417")
def test_the_period_and_the_switch_take_effect(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """On mongod 8.2.11 a longer period holds the sample, a shorter one
    takes effect at once, and switching sampling off keeps the last sample."""
    assert _period_takes_effect(rust_mongo) == _period_takes_effect(mongod_rs) == (True, True)


def _ftdc_files(client: Any, dbpath: str) -> tuple:
    directory = os.path.join(dbpath, "diagnostic.data")
    try:
        reported = client.admin.command(
            {"getParameter": 1, "diagnosticDataCollectionDirectoryPath": 1}
        )["diagnosticDataCollectionDirectoryPath"]
    except pymongo.errors.OperationFailure as e:
        reported = ("err", e.code)
    names = os.listdir(directory) if os.path.isdir(directory) else []
    pattern = r"metrics\.\d{4}-\d\d-\d\dT\d\d-\d\d-\d\dZ-\d{5}"
    return reported == directory, any(re.fullmatch(pattern, n) for n in names)


@pytest.mark.backlog_fixed("RM-417")
def test_samples_are_written_to_diagnostic_data(
    tmp_path: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """Like mongod 8.2.11, the server wrote its samples to
    `<dbpath>/diagnostic.data`, a `metrics.<time>-00000` file it named in
    `diagnosticDataCollectionDirectoryPath`."""
    dbpath = mongod_rs.admin.command("getCmdLineOpts")["parsed"]["storage"]["dbPath"]
    store = str(tmp_path / "store")
    with rust_mongo_server(store) as rust:
        _latest_sample(rust)
        ours = _ftdc_files(rust, store)
    assert ours == _ftdc_files(mongod_rs, dbpath) == (True, True)


def _archive_types(dbpath: str) -> list:
    """The `type` of each document in `diagnostic.data`'s archive files, in
    file order."""
    directory = os.path.join(dbpath, "diagnostic.data")
    types = []
    for name in sorted(os.listdir(directory)):
        if name.startswith("metrics.") and name != "metrics.interim":
            with open(os.path.join(directory, name), "rb") as f:
                types += [d["type"] for d in bson.decode_all(f.read())]
    return types


@pytest.mark.backlog_fixed("RM-690")
def test_the_archive_records_the_parameters(
    tmp_path: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 opened each archive file with its metadata (`type: 0`)
    and then its periodic metadata (`type: 2`, `{start, getParameter,
    getClusterParameter, end}`, `count: 0`), before the first chunk."""
    dbpath = mongod_rs.admin.command("getCmdLineOpts")["parsed"]["storage"]["dbPath"]
    store = str(tmp_path / "store")
    with rust_mongo_server(store) as rust:
        _latest_sample(rust)
    assert _archive_types(store)[:2] == _archive_types(dbpath)[:2] == [0, 2]


def _periodic_deltas(client: Any, dbpath: str) -> list:
    """The `type: 2` documents a run of parameter changes adds to the
    archive, each change made once the one before it is archived: `count`,
    the field order, and each collector's fields, the stamps' values left
    out (a cluster parameter list is cut to the parameter changed)."""
    directory = os.path.join(dbpath, "diagnostic.data")

    def periodic() -> list:
        out = []
        for name in sorted(os.listdir(directory)) if os.path.isdir(directory) else []:
            if name.startswith("metrics.2"):
                with open(os.path.join(directory, name), "rb") as f:
                    data = f.read()
                # A document still being appended is read on the next pass.
                while len(data) >= 4 and len(data) >= (n := int.from_bytes(data[:4], "little")):
                    document = bson.decode(data[:n])
                    data = data[n:]
                    if document["type"] == 2:
                        out.append(document)
        return out

    def wait_for(count: int) -> None:
        deadline = time.monotonic() + 15
        while len(periodic()) < count and time.monotonic() < deadline:
            time.sleep(0.05)

    def collector(fields: dict) -> list:
        shown = []
        for name, value in fields.items():
            if name in ("start", "end"):
                value = type(value).__name__
            elif name == "clusterParameters":
                value = [p for p in value if p["_id"] == "changeStreamOptions"]
            shown.append((name, value))
        return shown

    wait_for(1)
    changes = [
        {"setParameter": 1, "notablescan": True},
        {"setParameter": 1, "notablescan": False, "cursorTimeoutMillis": 1234},
        {"setParameter": 1, "cursorTimeoutMillis": 600000},
        {
            "setClusterParameter": {
                "changeStreamOptions": {"preAndPostImages": {"expireAfterSeconds": 100}}
            }
        },
    ]
    for i, change in enumerate(changes):
        client.admin.command(change)
        wait_for(i + 2)
        # Captures that find nothing changed write nothing.
        time.sleep(0.5)
    return [
        (
            list(document),
            document["count"],
            [
                (name, collector(value) if isinstance(value, dict) else type(value).__name__)
                for name, value in document["doc"].items()
            ],
        )
        for document in periodic()[1:]
    ]


_ATTEMPTS = 5
_CHANGED_BY_THE_TEST = {"notablescan", "cursorTimeoutMillis", "changeStreamOptions"}


def _parameters_moved_by_others(deltas: list) -> list:
    """The parameters the `type: 2` documents of `_periodic_deltas` name
    that the test did not change."""
    named = []
    for _, _, collectors in deltas:
        for _, fields in collectors:
            if not isinstance(fields, list):
                continue
            for name, value in fields:
                if name in ("start", "end"):
                    continue
                if name == "clusterParameters":
                    named += [p["_id"] for p in value]
                else:
                    named.append(name)
    return sorted({n for n in named if n not in _CHANGED_BY_THE_TEST})


def _names(collectors: list) -> set:
    """The parameters one delta's collectors name."""
    named = set()
    for _, fields in collectors:
        if not isinstance(fields, list):
            continue
        for name, value in fields:
            if name in ("start", "end"):
                continue
            named |= {p["_id"] for p in value} if name == "clusterParameters" else {name}
    return named


# The parameters `_periodic_deltas`'s one change of two names.
_CHANGED_TOGETHER = {"notablescan", "cursorTimeoutMillis"}


def _split_changes(deltas: list) -> list:
    """The consecutive pairs of deltas that are one `setParameter` of
    `_CHANGED_TOGETHER` seen by two captures: mongod applies the parameters
    of a command one after the other, and a capture (one every 100 ms) that
    falls between them archives the first alone and the next capture the
    second (measured 2026-12-12 on mongod 8.2.11 in 1 of 150 runs: a delta
    of `cursorTimeoutMillis` alone, 106 ms before one of `notablescan`
    alone, where a run of the same test archives one delta of both). The
    two halves are disjoint and together are the whole change; no run
    that archived each change whole has such a pair."""
    pairs = []
    for i in range(len(deltas) - 1):
        first, second = _names(deltas[i][2]), _names(deltas[i + 1][2])
        # The second change is the one made of two parameters: its whole
        # delta is the second, its halves the second and the third.
        halves = first and second and not first & second
        if deltas[i][1] == 2 and halves and first | second == _CHANGED_TOGETHER:
            pairs.append((i, sorted(first), sorted(second)))
    return pairs


@pytest.mark.backlog_fixed("RM-690")
def test_the_archive_records_each_parameter_change(tmp_path: Any) -> None:
    """mongod 8.2.11 wrote a `type: 2` document for each change of a
    parameter, counting up, holding only the changed fields of the
    collectors that changed; this server wrote none until 2026-11-30."""
    from tests.mongod_reference import MONGOD, _start_mongod, _stop_mongod

    assert MONGOD, "no mongod on PATH: the reference server is required"
    parameters = (
        "--setParameter",
        "diagnosticDataCollectionMetadataCaptureFrequency=1",
        "--setParameter",
        "diagnosticDataCollectionPeriodMillis=100",
    )
    # A run is mongod's own state moving under it, not its answer to the
    # changes, in two cases the data itself shows, and is run again (up to a
    # bound; the failure names what was seen): a delta names a parameter
    # this test did not change, or one `setParameter` of two parameters is
    # seen by two captures, one after each of its parameters (see
    # `_split_changes`). Anything else (a fifth delta that is neither, a
    # missing one) is not excused: the failure shows the whole reference
    # (RM-219).
    disturbed = []
    for _ in range(_ATTEMPTS):
        proc, uri, dbpath = _start_mongod(extra_args=parameters)
        try:
            with pymongo.MongoClient(uri, directConnection=True) as client:
                reference = _periodic_deltas(client, str(dbpath))
        finally:
            _stop_mongod(proc, dbpath)
        moved = _parameters_moved_by_others(reference)
        split = _split_changes(reference)
        if not moved and not split:
            break
        disturbed.append({"moved": moved, "split": split})
    else:
        pytest.fail(f"mongod was disturbed in each of {_ATTEMPTS} runs: {disturbed}")
    assert [count for _, count, _ in reference] == [1, 2, 3, 4], (
        "the probe's own check",
        reference,
    )
    store = str(tmp_path / "store")
    with rust_mongo_server(store, "--standalone", *parameters) as rust:
        ours = _periodic_deltas(rust, store)
    assert ours == reference


@pytest.mark.backlog_fixed("RM-690")
def test_the_capture_frequency_is_a_parameter(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11's `diagnosticDataCollectionMetadataCaptureFrequency` is
    300 by default, at least 1, and settable at startup and at runtime; this
    server answered 72 until 2026-11-30."""
    name = "diagnosticDataCollectionMetadataCaptureFrequency"

    def ask(client: Any) -> list:
        def run(command: dict) -> Any:
            try:
                reply = client.admin.command(command)
                return reply.get(name, reply.get("was"))
            except pymongo.errors.OperationFailure as e:
                return (e.code, e.details["errmsg"])

        out = [run({"getParameter": {"showDetails": True}, name: 1})]
        for value in (0, -1, 1.5, "x", None, True, 2**40, 300):
            out.append(run({"setParameter": 1, name: value}))
        return out

    assert ask(rust_mongo) == ask(mongod_rs)


@pytest.mark.backlog_fixed("RM-690")
def test_the_sample_switches_are_parameters(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 registers the two FTDC switches that add to the sample,
    `diagnosticDataCollectionEnableLatencyHistograms` and
    `diagnosticDataCollectionVerboseTCMalloc`; this server answered 72
    until 2026-11-29."""

    def ask(client: Any) -> dict:
        names = [
            "diagnosticDataCollectionEnableLatencyHistograms",
            "diagnosticDataCollectionVerboseTCMalloc",
        ]
        out = {}
        for n in names:
            try:
                out[n] = client.admin.command({"getParameter": 1, n: 1}).get(n)
            except pymongo.errors.OperationFailure as e:
                out[n] = ("err", e.code)
        return out

    assert ask(rust_mongo) == ask(mongod_rs)


PESSIMISTIC = "pessimisticConnectivityCheckForAcceptedConnections"


def _departed_clients(client: Any) -> tuple:
    """What the server makes of clients that left before it accepted them,
    with the pessimistic check off and then on: how many more it says it
    discarded for a client that only connected, and for one that also sent
    bytes. They queue, and leave, while the server is stopped."""
    admin = client.admin
    address, pid = client.address, int(admin.command("serverStatus")["pid"])

    def discarded() -> int:
        return _latest_sample(client)["transportLayerStats"]["connsDiscardedDueToClientDisconnect"]

    def leave(sent: bytes) -> int:
        before = discarded()
        try:
            stop_process(pid)
            for _ in range(3):
                with socket.create_connection(address, timeout=5) as s:
                    if sent:
                        s.sendall(sent)
            time.sleep(0.2)
        finally:
            os.kill(pid, signal.SIGCONT)
        # A connection made after them is accepted after them. It polls: a
        # streaming client also opens a round-trip monitor's connection in
        # the background, which closing it can leave queued, and Linux
        # mongod 8.2.11 then counts a fourth departed client (CI run
        # 46641804322: `[4, 3]`).
        with pymongo.MongoClient(
            *address, directConnection=True, serverMonitoringMode="poll"
        ) as later:
            later.admin.command("ping")
        return discarded() - before

    default = admin.command("getParameter", 1, **{PESSIMISTIC: 1})[PESSIMISTIC]
    off = leave(b"")
    was = admin.command("setParameter", 1, **{PESSIMISTIC: True})["was"]
    try:
        on = [leave(b""), leave(b"hello")]
    finally:
        admin.command("setParameter", 1, **{PESSIMISTIC: False})
    return (default, off, was, on)


@pytest.mark.backlog_fixed("RM-690")
def test_the_pessimistic_check_discards_departed_clients(
    tmp_path: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """With `pessimisticConnectivityCheckForAcceptedConnections` on (off by
    default), Linux mongod 8.2.11 discards and counts each connection whose
    client left before it was accepted, bytes sent or not; macOS mongod has
    the parameter and discards none. This server answered 72 for it."""
    theirs = _departed_clients(mongod_rs)
    n = 3 if OS == "linux" else 0
    assert theirs == (False, 0, False, [n, n])
    with rust_mongo_server(tmp_path / "store") as rust:
        try:
            ours: Any = _departed_clients(rust)
        except pymongo.errors.OperationFailure as e:
            ours = ("err", e.code)
    assert ours == theirs


def _backlog_depths(address: tuple) -> list:
    """The TCP listener's backlog depth in FTDC as seven clients queue behind
    an accept: held during the first, then before the second, then during
    the second, and once they have drained. The client polls, so that it
    opens no connection of its own while accepts are held."""
    during = "asioTransportLayerHangDuringAcceptCallback"
    before = "asioTransportLayerHangBeforeAcceptCallback"
    out, clients = [], []
    with pymongo.MongoClient(
        *address, directConnection=True, maxPoolSize=1, serverMonitoringMode="poll"
    ) as client:
        admin = client.admin

        def hold(name: str, mode: str) -> None:
            admin.command("configureFailPoint", name, mode=mode)

        def depth() -> None:
            time.sleep(1)
            stats = _latest_sample(client)["transportLayerStats"]
            ((_, value),) = stats["listenerSocketBacklogQueueDepths"][-1].items()
            out.append((type(value).__name__, value))

        admin.command("ping")
        time.sleep(1)
        try:
            hold(during, "alwaysOn")
            clients = [socket.create_connection(address, timeout=5) for _ in range(8)]
            depth()
            hold(before, "alwaysOn")
            hold(during, "off")
            depth()
            hold(during, "alwaysOn")
            hold(before, "off")
            depth()
            hold(during, "off")
            depth()
        finally:
            hold(during, "off")
            hold(before, "off")
            for s in clients:
                s.close()
    return out


@pytest.mark.backlog_fixed("RM-690")
def test_the_backlog_depth_is_measured_as_each_accept_starts(
    tmp_path: Any,
    mongod_rs_failpoints: Any,
) -> None:
    """Linux mongod 8.2.11 measures the listener's backlog as it starts each
    accept, the connection that accept then takes included, so a drained
    listener says 0 again; macOS mongod always says 0. This server said 0,
    and ignored the two failpoints that hold an accept."""
    theirs = _backlog_depths(mongod_rs_failpoints.address)
    held = 7 if OS == "linux" else 0
    assert theirs == [("int", n) for n in (0, 0, held, 0)]
    with rust_mongo_server(tmp_path / "store", "--enable-test-commands") as rust:
        ours = _backlog_depths(rust.address)
    assert ours == theirs


@pytest.mark.backlog_fixed("RM-895")
def test_server_status_latency_histograms(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 answers `serverStatus` with `opLatencies: {histograms:
    true}` with a `histogram` array under each of `commands`, `reads`,
    `writes` and `transactions` (what FTDC's
    `diagnosticDataCollectionEnableLatencyHistograms` asks for); this server
    left them out."""

    def keys(client: Any) -> dict:
        client.admin.command("ping")
        s = client.admin.command({"serverStatus": 1, "opLatencies": {"histograms": True}})
        return {k: "histogram" in v for k, v in s["opLatencies"].items()}

    assert keys(rust_mongo) == keys(mongod_rs)


def _latency_shape(client: Any, *asked: Any) -> Any:
    """Each entry's fields and their types, for a `serverStatus` with
    `opLatencies` set to `asked`, or without it."""
    cmd = {"serverStatus": 1, **({"opLatencies": asked[0]} if asked else {})}
    section = client.admin.command(cmd).get("opLatencies")
    return section and [(k, [(f, type(v)) for f, v in e.items()]) for k, e in section.items()]


@pytest.mark.backlog_fixed("RM-895")
@pytest.mark.parametrize(
    "asked",
    [
        {},
        {"histograms": False, "slowBuckets": True},
        {"slowBuckets": True},
        {"histograms": True, "slowBuckets": True},
        {"histograms": True, "bogus": 1},
        *({"histograms": v} for v in (0, 1, 0.5, "x", None, {})),
        1,
        "x",
        [{"histograms": True}],
    ],
    ids=repr,
)
def test_what_asks_for_latency_histograms(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    asked: Any,
) -> None:
    """Only a document asks mongod 8.2.11 for histograms, with a true
    `histograms` of any type."""
    ours = _latency_shape(rust_mongo, asked)
    assert ours is not None
    assert ours == _latency_shape(mongod_rs, asked)


def _transaction_histograms(client: Any) -> tuple:
    """The transactions' histogram, plain and with `slowBuckets` at several
    `slowms`, after a fast transaction and one of at least 150 ms."""
    client.drop_database("rm895")
    client.rm895.a.insert_one({"_id": 1})
    for pause in (0, 0.15):
        with client.start_session() as session, session.start_transaction():
            client.rm895.a.find_one({}, session=session)
            time.sleep(pause)

    def read(**options: Any) -> tuple:
        reply = client.admin.command(
            {"serverStatus": 1, "opLatencies": {"histograms": True, **options}}
        )
        entry = reply["opLatencies"]["transactions"]
        return [(b["micros"], b["count"]) for b in entry["histogram"]], entry["ops"]

    slow = {}
    was = client.admin.command({"profile": -1})["slowms"]
    try:
        for ms in (0, 100, 100_000, -1):
            client.admin.command({"profile": 0, "slowms": ms})
            slow[ms] = read(slowBuckets=True)[0]
    finally:
        client.admin.command({"profile": 0, "slowms": was})
    return *read(), slow


@pytest.mark.backlog_fixed("RM-895")
def test_slow_buckets_are_merged_from_slowms(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """With `slowBuckets` mongod 8.2.11 reports the buckets at or above
    `slowms` as one, whose `micros` is the bound of the first filled one plus
    one; a negative `slowms` merges none. The durations are each server's
    own, so each reply is checked against that server's whole histogram."""
    for client in (mongod_rs, rust_mongo):
        whole, ops, slow = _transaction_histograms(client)
        assert sum(n for _, n in whole) == ops
        assert whole[0][0] < 100_000 <= whole[-1][0]
        for ms, got in slow.items():
            threshold = ms * 1000 if ms >= 0 else float("inf")
            merged = [(b, n) for b, n in whole if b >= threshold]
            want = [(b, n) for b, n in whole if b < threshold]
            if merged:
                want.append((merged[0][0] + 1, sum(n for _, n in merged)))
            assert got == want, (client.address, ms)


@pytest.mark.backlog_fixed("RM-1027")
@pytest.mark.parametrize("section", ["opLatencies", "network", "wiredTiger"])
def test_a_null_server_status_section_is_left_out(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    section: str,
) -> None:
    """mongod 8.2.11 reads a section's `null` as false, as it does 0; this
    server kept the section."""

    def kept(client: Any) -> list:
        return [
            section in client.admin.command({"serverStatus": 1, section: v})
            for v in (None, 0, 0.5, "x", {})
        ]

    assert kept(rust_mongo) == kept(mongod_rs)


@pytest.mark.backlog_fixed("RM-1028")
def test_op_latencies_names_queryable_encryption(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """Each `opLatencies` entry of mongod 8.2.11 ends with
    `queryableEncryptionLatencyMicros`; this server's had no such field."""
    assert _latency_shape(rust_mongo) == _latency_shape(mongod_rs)


@pytest.mark.backlog_fixed("RM-1032")
def test_a_db_hash_is_timed_as_a_read(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 counts a `dbHash` among `opLatencies.reads`, not
    `commands`; this server counted it as a command. mongod's own background
    reads are counted too, so each server runs enough to tell."""

    def reads(client: Any) -> bool:
        def ops() -> int:
            return client.admin.command("serverStatus")["opLatencies"]["reads"]["ops"]

        before = ops()
        for _ in range(50):
            client.rm895.command("dbHash")
        return ops() - before >= 50

    assert reads(mongod_rs)
    assert reads(rust_mongo)


def _set_framework(client: Any, db: str, query: dict, framework: str) -> None:
    _clear(client)
    client.admin.command(
        {"setQuerySettings": dict(query, **{"$db": db}), "settings": {"queryFramework": framework}}
    )


def _mod_by_zero(client: Any, run: Any) -> Any:
    try:
        return ("ok", run())
    except pymongo.errors.OperationFailure as e:
        return ("err", e.code)


def _engine_choice(client: Any) -> dict:
    client.drop_database("rm219f")
    db = client.rm219f
    db.a.insert_many([{"x": i, "y": i % 2} for i in range(5)])
    out = {}
    find = {"find": "a", "filter": {"x": 1}}
    _set_framework(client, "rm219f", find, "sbe")
    out["find under sbe"] = db.command("explain", find)["explainVersion"]
    group = {"aggregate": "a", "pipeline": [{"$group": {"_id": "$y"}}], "cursor": {}}
    _set_framework(client, "rm219f", group, "classic")
    out["$group under classic"] = db.command("explain", group)["explainVersion"]
    # The engines fail `$mod` by zero with their own codes: SBE 4848403,
    # classic 16610.
    by_zero = {"$expr": {"$eq": [{"$mod": ["$x", 0]}, 1]}}
    _set_framework(client, "rm219f", {"find": "a", "filter": by_zero}, "sbe")
    out["find $mod by zero"] = _mod_by_zero(client, lambda: list(db.a.find(by_zero)))
    pipeline = [{"$group": {"_id": {"$mod": ["$x", 0]}}}]
    _set_framework(
        client, "rm219f", {"aggregate": "a", "pipeline": pipeline, "cursor": {}}, "classic"
    )
    out["$group $mod by zero"] = _mod_by_zero(client, lambda: list(db.a.aggregate(pipeline)))
    _clear(client)
    return out


@pytest.mark.backlog_fixed("RM-418")
def test_query_framework_chooses_the_engine(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """Under `queryFramework: "sbe"` mongod ran a plain `find` in its
    slot-based engine (`explainVersion` 2, SBE's errors), and under
    `"classic"` it kept a `$group` it would push into SBE classic."""
    assert _engine_choice(rust_mongo) == _engine_choice(mongod_rs)


def _debug_shape(client: Any) -> list:
    client.drop_database("rm219f")
    client.rm219f.a.insert_many([{"x": i} for i in range(5)])
    _set_framework(client, "rm219f", {"find": "a", "filter": {"x": 1}}, "sbe")
    debug = [
        e.get("debugQueryShape")
        for e in client.admin.aggregate([{"$querySettings": {"showDebugQueryShape": True}}])
    ]
    _clear(client)
    return debug


@pytest.mark.backlog_fixed("RM-418")
def test_show_debug_query_shape(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """`showDebugQueryShape` gave no `debugQueryShape`; each setting with a
    representative query now carries its shape with debug type strings."""
    assert _debug_shape(rust_mongo) == _debug_shape(mongod_rs)


def _unshaped_setting(client: Any) -> tuple:
    client.drop_database("rm219j")
    client.rm219j.a.insert_many([{"x": i} for i in range(3)])
    query = {"find": "a", "filter": {"$jsonSchema": {"required": ["x"]}}}
    try:
        _set_framework(client, "rm219j", query, "classic")
    except pymongo.errors.OperationFailure as e:
        return ("err", e.code)
    n = len(list(client.admin.aggregate([{"$querySettings": {}}])))
    _clear(client)
    return ("ok", n)


@pytest.mark.backlog_fixed("RM-418")
def test_setting_for_a_query_the_server_does_not_shape(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """A setting for a `$jsonSchema` query was refused 115, as a query
    `query_shape.rs` did not shape; since 2026-11-16 (RM-358) it is shaped
    and the setting is kept, as on mongod."""
    assert _unshaped_setting(rust_mongo) == _unshaped_setting(mongod_rs)


def _oplog_storage_stats(client: Any) -> tuple:
    client.rm219o.a.insert_one({})
    try:
        rows = list(client.local["oplog.rs"].aggregate([{"$collStats": {"storageStats": {}}}]))
    except pymongo.errors.OperationFailure as e:
        return ("err", e.code)
    stats = rows[0]["storageStats"]
    return ("ok", stats.get("capped"), stats.get("count", 0) > 0, stats.get("size", 0) > 0)


@pytest.mark.backlog_fixed("RM-419")
def test_oplog_storage_stats(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """`$collStats: {storageStats: {}}` on `local.oplog.rs` was refused with
    26 NamespaceNotFound; it now answers as for any collection: capped, with
    its entries counted and sized."""
    assert _oplog_storage_stats(rust_mongo) == _oplog_storage_stats(mongod_rs)


_MIB16 = 16 * 1024 * 1024


def _apply_ops_past_16mb(client: Any) -> tuple:
    db = client["rm416a"]
    client.drop_database("rm416a")
    db.a.insert_one({"_id": 1})
    big = {"_id": 2, "s": "x" * (_MIB16 + 1024)}
    try:
        r = client.admin.command("applyOps", [{"op": "i", "ns": "rm416a.a", "o": big}])
    except pymongo.errors.OperationFailure as e:
        return ("err", e.code)
    stored = db.a.find_one({"_id": 2})
    return (r["applied"], r["results"], len(bson.encode(stored)) if stored else None)


@pytest.mark.backlog_fixed("RM-416")
def test_apply_ops_inserts_past_16mb(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """mongod 8.2 applied an `applyOps` insert of a document a little over
    16 MB, as oplog application allows, and a find read it back."""
    assert _apply_ops_past_16mb(rust_mongo) == _apply_ops_past_16mb(mongod_rs)


def _filemd5_partial(client: Any) -> list:
    db = client["rm416f"]
    client.drop_database("rm416f")
    db.fs.chunks.create_index([("files_id", 1), ("n", 1)], unique=True)
    db.fs.chunks.insert_many(
        [
            {"files_id": 1, "n": 0, "data": bson.Binary(b"abc")},
            {"files_id": 1, "n": 1, "data": bson.Binary(b"d" * 70)},
            {"files_id": 1, "n": 3, "data": bson.Binary(b"zz")},
        ]
    )

    def answer(cmd: dict) -> Any:
        try:
            r = db.command({"filemd5": 1, "root": "fs", **cmd})
        except pymongo.errors.OperationFailure as e:
            return ("err", e.code, e.details.get("errmsg"))
        return {
            k: (bytes(v).hex() if k == "md5state" else v)
            for k, v in r.items()
            if k in ("md5state", "numChunks", "md5")
        }

    state = db.command({"filemd5": 1, "root": "fs", "partialOk": True})["md5state"]
    return [
        answer({"partialOk": True}),
        answer({"partialOk": 1, "startAt": 1}),
        answer({"partialOk": True, "startAt": 3, "md5state": state}),
        answer({"partialOk": True, "startAt": 9}),
        answer({"partialOk": True, "md5state": bson.Binary(b"x" * 10)}),
        answer({"partialOk": True, "md5state": "x"}),
        answer({"partialOk": False, "md5state": "x"}),
    ]


@pytest.mark.backlog_fixed("RM-416")
def test_filemd5_partial_ok(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """mongod 8.2 answered `filemd5` with `partialOk` with its MD5 state
    (`md5state`, libtomcrypt's 416-byte `hash_state`), took one back with
    `startAt` to resume, and stopped at a missing chunk instead of failing."""
    assert _filemd5_partial(rust_mongo) == _filemd5_partial(mongod_rs)


def _db_check_extra_keys(client: Any) -> Any:
    db = client["rm416d"]
    client.drop_database("rm416d")
    db.a.insert_many([{"_id": i, "x": i % 3} for i in range(5)])
    db.a.create_index("x")
    try:
        db.command(
            {
                "dbCheck": "a",
                "validateMode": "extraIndexKeysCheck",
                "secondaryIndex": "x_1",
                "maxDocsPerBatch": 2,
            }
        )
    except pymongo.errors.OperationFailure as e:
        return ("err", e.code)
    # mongod runs the check in the background: wait for its stop entry.
    oplog = client.local["oplog.rs"]
    deadline = time.monotonic() + 10
    while True:
        entries = [e["o"] for e in oplog.find({"o.dbCheck": "rm416d.a"}).sort("$natural", 1)]
        if any(o.get("type") == "stop" for o in entries) or time.monotonic() > deadline:
            break
        time.sleep(0.05)
    return [
        (
            o.get("type"),
            o.get("md5"),
            o.get("batchStart"),
            o.get("batchEnd"),
            o.get("lastKeyChecked"),
        )
        for o in entries
    ]


@pytest.mark.backlog_fixed("RM-416")
def test_db_check_extra_index_keys(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """mongod 8.2 ran `dbCheck`'s `extraIndexKeysCheck`: a batch entry per
    run of index keys, ending on a key boundary, each carrying the MD5 of
    the batch's KeyString-encoded keys. The wider sweep is
    `tests/mongod_live/test_db_check_extra_index_keys.py`."""
    assert _db_check_extra_keys(rust_mongo) == _db_check_extra_keys(mongod_rs)


def _db_check_extra_keys_remainder(client: Any) -> list:
    db = client["rm416r"]
    client.drop_database("rm416r")
    out: list = []
    cases = [
        (
            "dec",
            [{"_id": 1, "x": bson.Decimal128("1.5")}, {"_id": 2, "x": bson.Decimal128("0.1")}],
            "x",
        ),
        ("geo", [{"_id": 1, "x": {"type": "Point", "coordinates": [1, 2]}}], [("x", "2dsphere")]),
        ("flat", [{"_id": 1, "x": [1, 2]}], [("x", "2d")]),
        ("wild", [{"_id": 1, "x": 1, "y": "a"}], [("$**", 1)]),
    ]
    for name, docs, key in cases:
        db[name].insert_many(docs)
        index = db[name].create_index(key)
        try:
            db.command(
                {"dbCheck": name, "validateMode": "extraIndexKeysCheck", "secondaryIndex": index}
            )
        except pymongo.errors.OperationFailure as e:
            out.append((name, "err", e.code))
            continue
        ns = f"rm416r.{name}"
        deadline = time.monotonic() + 10
        while True:
            entries = [e["o"] for e in client.local["oplog.rs"].find({"o.dbCheck": ns})]
            if any(o.get("type") == "stop" for o in entries) or time.monotonic() > deadline:
                break
            time.sleep(0.05)
        out.append(
            (name, [(o["md5"], o["lastKeyChecked"]) for o in entries if o.get("type") == "batch"])
        )
    client.drop_database("rm416r")
    return out


@pytest.mark.backlog_fixed("RM-688")
def test_db_check_extra_index_keys_remainder(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """RM-688 (fixed): as mongod 8.2.11 does, this server ran
    `extraIndexKeysCheck` over Decimal128 keys (since RM-838) and abandoned it
    on a 2dsphere, 2d or wildcard index with a health-log warning between its
    start and stop entries, writing no batch; it had refused them (115)."""
    assert _db_check_extra_keys_remainder(rust_mongo) == _db_check_extra_keys_remainder(mongod_rs)


def _apply_ops_other_entries(client: Any) -> list:
    out = []
    for entry in [
        {"op": "c", "ns": "rm416o.$cmd", "o": {"createDatabaseMetadata": "rm416o"}},
        {"op": "c", "ns": "rm416o.$cmd", "o": {"importCollection": "rm416o.c"}},
    ]:
        try:
            client.admin.command("applyOps", [entry])
            out.append("ok")
        except pymongo.errors.OperationFailure as e:
            out.append(e.code)
    return out


@pytest.mark.backlog_fixed("RM-688")
def test_apply_ops_other_entries(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """RM-688 (fixed): as on mongod 8.2.11, an `applyOps`
    `createDatabaseMetadata` entry applied as a no-op and an `importCollection`
    entry was parsed as `importCollectionOplogEntry` (40414 for a missing
    field); this server had refused both as unknown (115)."""
    assert _apply_ops_other_entries(rust_mongo) == _apply_ops_other_entries(mongod_rs)


def _update_entries(client: Any) -> dict:
    db = client["rm416u"]
    client.drop_database("rm416u")
    db.u.insert_one({"_id": 1})

    def apply(entry: dict) -> Any:
        try:
            r = client.admin.command("applyOps", [{"ns": "rm416u.u", **entry}])
            return ("ok", r["results"])
        except pymongo.errors.OperationFailure as e:
            return (e.code, e.details.get("errmsg"), e.details.get("results"))

    big = "z" * (_MIB16 + 10)
    return {
        "replace missing, no b": apply({"op": "u", "o": {"_id": 8, "s": "z"}, "o2": {"_id": 8}}),
        "upsert past 16 MB": apply(
            {"op": "u", "o": {"_id": 9, "s": big}, "o2": {"_id": 9}, "b": True}
        ),
        "insert replacing past 16 MB": apply({"op": "i", "o": {"_id": 1, "s": big}}),
        "ids": sorted(d["_id"] for d in db.u.find({}, {"_id": 1})),
    }


@pytest.mark.backlog_fixed("RM-540")
def test_apply_ops_update_entries(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """RM-540 (fixed): as on mongod 8.2.11, this server did not apply a `u`
    replacement of a missing document without `b: true` (the entry is `false`
    in `results`, the command 8), and
    refused a document past 16 MB that a `u` upsert would insert (17420) or
    an `i` entry would replace (17419)."""
    assert _update_entries(rust_mongo) == _update_entries(mongod_rs)


@pytest.mark.backlog_fixed("RM-690")
def test_a_change_seen_in_two_captures_is_told_from_one_seen_whole() -> None:
    """The deltas of a run whose second change was archived in halves
    (recorded 2026-12-12, mongod 8.2.11) are a split change; those of a run
    that archived each whole are not, nor is a stray parameter."""

    def delta(count: int, *names: str) -> tuple:
        return ([], count, [("getParameter", [(n, 1) for n in names] + [("start", "datetime")])])

    whole = [
        delta(1, "notablescan"),
        delta(2, "notablescan", "cursorTimeoutMillis"),
        delta(3, "cursorTimeoutMillis"),
        delta(4, "changeStreamOptions"),
    ]
    halves = [
        delta(1, "notablescan"),
        delta(2, "cursorTimeoutMillis"),
        delta(3, "notablescan"),
        delta(4, "cursorTimeoutMillis"),
        delta(5, "changeStreamOptions"),
    ]
    assert _split_changes(whole) == []
    assert _split_changes(halves) == [(1, ["cursorTimeoutMillis"], ["notablescan"])]
    stray = [*whole, delta(5, "cursorTimeoutMillis")]
    assert _split_changes(stray) == []
