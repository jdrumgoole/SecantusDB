"""Gap tests for the items RM-040 was split into (Joe, 2026-11-16), each
measured against mongod 8.2.11 on 2026-11-30."""

from __future__ import annotations

import datetime
import threading
import time
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer, only_on
from tests.backlog.test_rm_057_084 import _login, auth_rust

pymongo = pytest.importorskip("pymongo")


def _fresh(client: Any, name: str) -> Any:
    client.drop_database(name)
    return client[name]


@pytest.mark.backlog_fixed("RM-922")
def test_sizes_are_the_tables_bytes_on_disk(rust_mongo: Any, mongod: Any) -> None:
    """After a checkpoint mongod's `storageSize` and index sizes are whole
    4096-byte blocks of each table's file, the compressed records smaller
    than `size`, and `dbStats` sums them. This server answered
    `dataSize` and an estimate of the entries."""

    def run(client: Any) -> tuple:
        db = _fresh(client, "rm040sz")
        db.c.insert_many([{"a": i, "s": "x" * 200} for i in range(2000)])
        db.c.create_index("a")
        client.admin.command("fsync")
        c, d = db.command("collStats", "c"), db.command("dbStats")
        files = [c["storageSize"], *c["indexSizes"].values()]
        return (
            [n > 0 and n % 4096 == 0 for n in files],
            c["storageSize"] < c["size"],
            (d["storageSize"], d["indexSize"]) == (c["storageSize"], c["totalIndexSize"]),
        )

    want = run(mongod)
    assert want == ([True] * 3, True, True)
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-923")
def test_build_info_names_the_macos_target(rust_mongo: Any, mongod: Any) -> None:
    """mongod's macOS build has a `macOS` block in `buildInfo`, and in
    `local.startup_log`'s `buildinfo`: the product version, kernel release
    and kernel version of the system it runs on, between
    `maxBsonObjectSize` and `storageEngines` (8.2.11). This server had no
    such block."""
    only_on("darwin", why="a Linux mongod's buildInfo has no macOS block")

    def run(client: Any) -> list:
        infos = [
            client.admin.command("buildInfo"),
            client.local.startup_log.find_one(sort=[("$natural", -1)])["buildinfo"],
        ]
        out = []
        for info in infos:
            keys = list(info)
            at = keys.index("maxBsonObjectSize")
            out.append((keys[at : at + 3], list(info.get("macOS", {}).items())))
        return out

    want = run(mongod)
    for keys, block in want:
        assert keys == ["maxBsonObjectSize", "macOS", "storageEngines"]
        assert [k for k, _ in block] == ["osProductVersion", "osRelease", "version"]
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-958")
def test_build_info_names_the_macos_target_os(rust_mongo: Any, mongod: Any) -> None:
    """macOS mongod 8.2.11 names its `buildEnvironment.target_os` `macOS`;
    this server gave Rust's name, `macos`."""
    only_on("darwin", why="macOS mongod says macOS where Rust says macos")

    def run(client: Any) -> str:
        return client.admin.command("buildInfo")["buildEnvironment"]["target_os"]

    want = run(mongod)
    assert want == "macOS"
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-924")
def test_latency_stats_count_operations(rust_mongo: Any, mongod: Any) -> None:
    """`latencyStats` counts a collection's reads and writes, and has a
    `transactions` section. This server's counted nothing."""

    def run(client: Any) -> tuple:
        db = _fresh(client, "rm040lat")
        db.c.insert_one({"a": 1})
        stats = [next(db.c.aggregate([{"$collStats": {"latencyStats": {}}}]))["latencyStats"]]
        db.c.insert_one({"a": 2})
        for _ in range(3):
            db.c.find_one({"a": 1})
        stats.append(next(db.c.aggregate([{"$collStats": {"latencyStats": {}}}]))["latencyStats"])
        return (
            {k: sorted(v) for k, v in stats[1].items()},
            stats[1]["writes"]["ops"] - stats[0]["writes"]["ops"],
            # The three finds and the first `$collStats` read.
            stats[1]["reads"]["ops"] - stats[0]["reads"]["ops"],
        )

    want = run(mongod)
    assert want[1] == 1, want
    assert run(rust_mongo) == want


def _accesses(client: Any, op: Any, colls: tuple[str, ...]) -> list:
    """What `op` adds to each collection's `latencyStats` and `top` counts,
    and whether a histogram holds every operation counted."""
    db = _fresh(client, "rm924")
    db.c.insert_many([{"_id": i, "a": i} for i in range(10)])
    db.o.insert_one({"_id": 1})
    db.command("create", "v", viewOn="c", pipeline=[])

    def latency(coll: str) -> dict:
        stage = {"$collStats": {"latencyStats": {"histograms": True}}}
        stats = next(db[coll].aggregate([stage]))["latencyStats"]
        for section in stats.values():
            assert sum(h["count"] for h in section["histogram"]) == section["ops"]
        return {name: section["ops"] for name, section in stats.items()}

    def top() -> dict:
        totals = client.admin.command("top")["totals"]
        return {coll: {k: v["count"] for k, v in totals[f"rm924.{coll}"].items()} for coll in colls}

    before = [latency(coll) for coll in colls]
    top_before = top()
    try:
        op(client, db)
        code = None
    except pymongo.errors.OperationFailure as exc:
        code = exc.code
    top_after = top()
    after = [latency(coll) for coll in colls]
    return [
        code,
        [{k: a[k] - b[k] for k in a if a[k] != b[k]} for a, b in zip(after, before, strict=True)],
        [
            {k: n - top_before[c][k] for k, n in top_after[c].items() if n != top_before[c][k]}
            for c in colls
        ],
    ]


_TWO_UPDATES = {"update": "c", "updates": [{"q": {}, "u": {"$set": {"x": 1}}}] * 2}
_BAD_QUERY = {"a": {"$zz": 1}}


def _transaction(client: Any, db: Any) -> None:
    with client.start_session() as s, s.start_transaction():
        db.c.insert_one({"_id": 100}, session=s)
        db.c.find_one({}, session=s)


def _bulk(client: Any, db: Any) -> None:
    ops = [pymongo.InsertOne({}, namespace=f"rm924.{c}") for c in "co"]
    client.bulk_write([*ops, pymongo.DeleteOne({}, namespace="rm924.c")])


def _lookup(source: str) -> dict:
    return {"$lookup": {"from": source, "localField": "a", "foreignField": "_id", "as": "x"}}


@pytest.mark.backlog_fixed("RM-924")
@pytest.mark.parametrize(
    ("op", "colls"),
    [
        (lambda _, db: db.c.insert_many([{}, {}]), ("c",)),
        (lambda _, db: db.command(_TWO_UPDATES), ("c",)),
        (_bulk, ("c", "o")),
        (_transaction, ("c",)),
        (lambda _, db: list(db.c.find().batch_size(3)), ("c",)),
        (lambda _, db: db.command({"find": "c", "zz": 1}), ("c",)),
        (lambda _, db: list(db.c.find(_BAD_QUERY)), ("c",)),
        (lambda _, db: db.c.find_one_and_delete(_BAD_QUERY), ("c",)),
        (lambda _, db: list(db.v.find()), ("c", "v")),
        (lambda _, db: list(db.v.aggregate([])), ("c", "v")),
        (lambda _, db: db.v.insert_one({}), ("c", "v")),
        (lambda _, db: list(db.c.aggregate([_lookup("o")])), ("c", "o")),
        (lambda _, db: list(db.o.aggregate([_lookup("v")])), ("c", "v", "o")),
        (lambda _, db: list(db.c.aggregate([{"$merge": "o"}])), ("c", "o")),
        (lambda _, db: list(db.c.aggregate([{"$out": "o"}])), ("c",)),
        (lambda _, db: db.command({"explain": {"find": "v"}}), ("c", "v")),
        (lambda _, db: db.c.create_index("a"), ("c",)),
        (lambda _, db: db.command({"validate": "c"}), ("c",)),
    ],
    ids=[
        "insert",
        "update-x2",
        "bulkWrite",
        "transaction",
        "getMore",
        "unparsed",
        "bad-find",
        "bad-findAndModify",
        "find-view",
        "aggregate-view",
        "insert-view",
        "lookup",
        "lookup-view",
        "merge",
        "out",
        "explain-view",
        "createIndexes",
        "validate",
    ],
)
def test_latency_stats_and_top_count_accesses(
    rust_mongo: Any, mongod_rs: Any, op: Any, colls: tuple[str, ...]
) -> None:
    """`latencyStats` and `top` count each access to a collection, one record
    for both (8.2.11). `top` here counted commands, under the one collection
    each names."""
    assert _accesses(rust_mongo, op, colls) == _accesses(mongod_rs, op, colls)


@pytest.mark.backlog_fixed("RM-924")
@pytest.mark.parametrize("how", ["drop", "rename", "replace", "out", "capped", "dropDatabase"])
def test_latency_stats_end_with_the_collection(rust_mongo: Any, mongod_rs: Any, how: str) -> None:
    """A collection's counts start again once it is dropped or replaced."""

    def run(client: Any) -> dict:
        db = _fresh(client, "rm924end")
        db.c.insert_one({})
        db.o.insert_one({})
        {
            "drop": lambda: db.c.drop(),
            "rename": lambda: db.c.rename("r"),
            "replace": lambda: db.o.rename("c", dropTarget=True),
            "out": lambda: list(db.o.aggregate([{"$out": "c"}])),
            "capped": lambda: db.command({"convertToCapped": "c", "size": 4096}),
            "dropDatabase": lambda: client.drop_database(db.name),
        }[how]()
        stats = next(db.c.aggregate([{"$collStats": {"latencyStats": {}}}]))["latencyStats"]
        return {name: section["ops"] for name, section in stats.items()}

    want = run(mongod_rs)
    assert want == {"commands": 0, "reads": 1, "writes": 0, "transactions": 0}
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-961")
def test_latency_stats_count_a_graph_lookups_searches(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 counts an access of a `$graphLookup`'s collection for
    each search it makes. This server read the collection once and counted
    nothing."""

    def run(client: Any) -> tuple:
        db = _fresh(client, "rm924graph")
        db.c.insert_many([{"_id": i} for i in range(10)])
        db.o.insert_one({"_id": 1})
        spec = {
            "from": "o",
            "startWith": "$_id",
            "connectFromField": "_id",
            "connectToField": "_id",
            "as": "x",
        }
        list(db.c.aggregate([{"$graphLookup": spec}]))
        stats = next(db.o.aggregate([{"$collStats": {"latencyStats": {}}}]))["latencyStats"]
        return stats["reads"]["ops"], stats["writes"]["ops"]

    want = run(mongod)
    assert want == (11, 1)  # the ten searches and the `$collStats`; the insert
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-962")
def test_top_lists_the_namespaces_it_has_counted(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's `top` lists each namespace it has a record of: one
    that was read and never existed, and not a collection whose record
    ended (`convertToCapped`) and has not been used since. This server
    listed the catalog's collections instead."""

    def run(client: Any) -> list:
        db = _fresh(client, "rm924top")
        db.o.insert_one({})
        db.command({"convertToCapped": "o", "size": 4096})
        list(db.nosuch.find())
        totals = client.admin.command("top")["totals"]
        return sorted(ns for ns in totals if ns.startswith("rm924top."))

    want = run(mongod)
    assert want == ["rm924top.nosuch"]
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-1082")
def test_top_lists_the_servers_own_reads(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's `top` lists the namespaces the server itself reads
    and writes, the oplog among them, with nothing asked of them by a
    client: its FTDC collector reads it every second. This server listed
    the oplog only after a change stream read it. A replica-set member's:
    a standalone mongod has no oplog and does not list one (the test
    compared against one until 2026-12-06)."""

    def run(client: Any) -> bool:
        return "local.oplog.rs" in client.admin.command("top")["totals"]

    assert run(mongod_rs) is True
    assert run(rust_mongo) is True


@pytest.mark.backlog_fixed("RM-1082")
def test_top_lists_the_servers_startup_reads(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's `top` lists the collections its replication and
    sessions machinery reads from startup, with nothing asked of them by a
    client: `admin.system.keys` among them, which its key manager reads
    and writes (measured 2026-12-06). This server kept no signing keys and
    listed none; the key manager is ported now
    (`tests/mongod_live/test_signing_keys.py`)."""

    def run(client: Any) -> bool:
        return "admin.system.keys" in client.admin.command("top")["totals"]

    assert run(mongod_rs)
    assert run(rust_mongo)


_SESSION_KEYS = ("total", "readLock", "writeLock", "queries", "insert", "update", "remove")


def _sessions_counts(client: Any, ns: str = "config.system.sessions") -> dict[str, int]:
    record = client.admin.command("top")["totals"].get(ns, {})
    keys = (*_SESSION_KEYS, "commands")
    return {k: record.get(k, {}).get("count", 0) for k in keys}


@pytest.mark.backlog_fixed("RM-1082")
def test_top_lists_the_sessions_machinerys_collection(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's `top` lists `config.system.sessions`, which its
    logical session cache's reaper looks at as it starts: a `listIndexes`
    (`readLock` and `commands`, once; measured eight starts in a row,
    2026-12-15), the refresh finding the set not yet configured. This server
    counted neither and listed none."""

    def run(client: Any) -> dict[str, int]:
        return _sessions_counts(client)

    want = run(mongod_rs)
    assert (want["total"], want["readLock"], want["commands"]) == (1, 1, 1)
    assert run(rust_mongo) == want


def _delta(client: Any, work: Any) -> dict[str, Any]:
    before = {ns: _sessions_counts(client, ns) for ns in ("config.system.sessions",)}
    txn_before = _sessions_counts(client, "config.transactions")["queries"]
    work()
    after = _sessions_counts(client, "config.system.sessions")
    out = {k: after[k] - before["config.system.sessions"][k] for k in after}
    out = {k: v for k, v in out.items() if v}
    txn = _sessions_counts(client, "config.transactions")["queries"] - txn_before
    if txn:
        out["transactions.queries"] = txn
    return out


@pytest.mark.backlog_fixed("RM-1082")
def test_top_counts_the_session_caches_jobs(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any
) -> None:
    """The cache's jobs, run by `refreshLogicalSessionCacheNow` and
    `reapLogicalSessionCacheNow`, count in `top` as mongod 8.2.11 counts
    them (measured 2026-12-15): the reaper a `listIndexes` of the sessions
    collection, and a read of `config.transactions` once the collection is
    set up; the refresh the same `listIndexes`, a `createIndexes` while the
    collection is missing, an update for each session used since the last
    refresh and a remove for each one ended. A cursor's session is looked up
    (a query) and not refreshed."""

    def run(client: Any) -> list:
        out = []
        refresh = lambda: client.admin.command("refreshLogicalSessionCacheNow")  # noqa: E731
        reap = lambda: client.admin.command("reapLogicalSessionCacheNow")  # noqa: E731
        db = client.rm1082s
        client.drop_database("rm1082s")
        out.append(("reap, missing", _delta(client, reap)))
        out.append(("refresh, missing", _delta(client, refresh)))
        out.append(("refresh, set up", _delta(client, refresh)))
        out.append(("reap, set up", _delta(client, reap)))
        used = []
        out.append(("a session's write", _delta(client, lambda: used.append(_write(db)))))
        out.append(("refresh, used", _delta(client, refresh)))
        out.append(("refresh, nothing new", _delta(client, refresh)))
        end = lambda: client.admin.command("endSessions", [used[0].session_id])  # noqa: E731
        _delta(client, end)
        out.append(("refresh, ended", _delta(client, refresh)))
        cursor = []
        out.append(("a cursor", _delta(client, lambda: cursor.append(_cursor(db)))))
        out.append(("refresh, cursor", _delta(client, refresh)))
        out.append(("refresh, cursor idle", _delta(client, refresh)))
        cursor[0][0].close()
        return out

    want = run(mongod_rs_test_commands)
    assert want[0][1] == {"total": 1, "readLock": 1, "commands": 1}
    assert run(rust_mongo_test_commands) == want


def _write(db: Any) -> Any:
    session = db.client.start_session()
    db.x.insert_one({"a": 1}, session=session)
    return session


def _cursor(db: Any) -> Any:
    session = db.client.start_session()
    db.x.insert_many([{"a": i} for i in range(5)], session=session)
    found = db.x.find(batch_size=2, session=session)
    next(found)
    return found, session


@pytest.mark.backlog_fixed("RM-1082")
def test_top_lists_the_other_startup_namespaces(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's `top` lists these `config` collections of a new set
    from its startup (measured 2026-12-15): the settings (two reads), the
    query analyzer's configuration and its sampler's three, and the
    critical sections of user writes. This server listed none."""
    names = (
        "config.analyzeShardKeySplitPoints",
        "config.queryAnalyzers",
        "config.sampledQueries",
        "config.sampledQueriesDiff",
        "config.settings",
        "config.user_writes_critical_sections",
    )

    def run(client: Any) -> list[str]:
        totals = client.admin.command("top")["totals"]
        return [ns for ns in names if ns in totals]

    # mongod lists `config.sampledQueriesDiff` (and the rest) when its
    # query-analysis sampler comes up with the set's primary, about 0.1 s
    # after the set reports a primary (measured 8.2.11, 2026-12-19: the
    # first `top` of a set just initiated lacks it, the next, 0.1 s on,
    # lists all six; run alone this test failed 5 times in 6). The state
    # mongod defines is its own listing, so wait for that and compare it.
    deadline = time.monotonic() + 30
    while run(mongod_rs) != list(names) and time.monotonic() < deadline:
        time.sleep(0.1)
    assert run(mongod_rs) == list(names)
    assert run(rust_mongo) == list(names)

    def counts(client: Any) -> dict[str, dict[str, int]]:
        totals = client.admin.command("top")["totals"]
        return {
            ns: {k: v["count"] for k, v in totals[ns].items() if k != "note" and v["count"]}
            for ns in (*names, "config.system.preimages")
        }

    # ... and counts them as mongod does (measured 2026-12-16, three new
    # sets, the same each time).
    assert counts(rust_mongo) == counts(mongod_rs)


@pytest.mark.backlog_fixed("RM-1082")
def test_top_counts_the_replset_configs_startup_write(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's `top` counts its replication machinery's writes of
    `local.system.replset` as it starts, under `writeLock` alone (measured
    2026-12-09: two at the initiation, one at each later start). This
    server listed nothing for it."""

    def run(client: Any) -> tuple[int, int, int]:
        r = client.admin.command("top")["totals"].get("local.system.replset", {})
        return (
            r.get("writeLock", {}).get("count", 0),
            r.get("readLock", {}).get("count", 0),
            r.get("queries", {}).get("count", 0),
        )

    for client in (mongod_rs, rust_mongo):
        writes, reads, queries = run(client)
        assert writes >= 1 and (reads, queries) == (0, 0)


@pytest.mark.backlog_fixed("RM-925")
def test_connection_status_lists_a_users_privileges(tmp_path: Any) -> None:
    """mongod 8.2.11 (`--auth`, measured 2026-11-30) lists what a
    `readWrite` user may do, `find` and `insert` among it, on the role's
    database and on its `system.js`. This server listed nothing."""
    with auth_rust(tmp_path) as (host, port):
        bob = _login(host, port, "bob", "p5b")
        info = bob.p5b.command("connectionStatus", showPrivileges=True)["authInfo"]
        bob.close()
    found = {
        p["resource"].get("collection"): ("find" in p["actions"], "insert" in p["actions"])
        for p in info["authenticatedUserPrivileges"]
        if p["resource"].get("db") == "p5b"
    }
    assert found == {"": (True, True), "system.js": (True, True)}


@pytest.mark.backlog_fixed("RM-925")
def test_connection_status_merges_privileges_by_resource(tmp_path: Any) -> None:
    """A role's own privileges and the ones it inherits are one entry for
    each resource, with mongod 8.2.11's actions in its order (`--auth`,
    measured 2026-12-01; the order of the entries changes there from run to
    run)."""
    resource = {"db": "p5b", "collection": "x"}
    with auth_rust(tmp_path) as (host, port):
        root = _login(host, port, "root", "admin")
        root.admin.command(
            "createRole",
            "inner",
            roles=[],
            privileges=[
                {"resource": resource, "actions": ["insert", "find"]},
                {"resource": {"db": "p5b", "system_buckets": "w"}, "actions": ["find"]},
            ],
        )
        root.admin.command(
            "createRole",
            "outer",
            roles=["inner"],
            privileges=[
                {"resource": resource, "actions": ["remove"]},
                {"resource": {"cluster": True}, "actions": ["shutdown"]},
            ],
        )
        root.admin.command("createUser", "carol", pwd="pw", roles=["outer"])
        root.close()
        carol = _login(host, port, "carol", "admin")
        info = carol.admin.command("connectionStatus", showPrivileges=True)["authInfo"]
        plain = carol.admin.command("connectionStatus")["authInfo"]
        carol.close()
    assert sorted(info["authenticatedUserPrivileges"], key=str) == sorted(
        [
            {"resource": resource, "actions": ["find", "insert", "remove"]},
            {"resource": {"db": "p5b", "system_buckets": "w"}, "actions": ["find"]},
            {"resource": {"cluster": True}, "actions": ["shutdown"]},
        ],
        key=str,
    )
    assert "authenticatedUserPrivileges" not in plain


def _role_pairs(client: Any) -> list:
    info = client.admin.command("connectionStatus")["authInfo"]
    return [(r["db"], r["role"]) for r in info["authenticatedUserRoles"]]


@pytest.mark.backlog_fixed("RM-963")
def test_connection_status_lists_inherited_roles(rust_mongo: Any) -> None:
    """mongod 8.2.11 (measured 2026-12-01, with `--auth` and without) lists
    the roles a user holds and those they inherit, by database and then
    name, as they are now. This server listed only the ones held, in the
    order granted, and without `--auth` missed another connection's grant."""
    admin = rust_mongo.admin
    admin.command("createRole", "rm963in", roles=["clusterMonitor"], privileges=[])
    admin.command(
        "createRole", "rm963out", roles=["rm963in", {"role": "read", "db": "p"}], privileges=[]
    )
    admin.command(
        "createUser", "rm963", pwd="pw", roles=[{"role": "dbOwner", "db": "p"}, "rm963out"]
    )
    host, port = rust_mongo.address
    user = _login(host, port, "rm963", "admin")
    try:
        want = [
            ("admin", "clusterMonitor"),
            ("admin", "rm963in"),
            ("admin", "rm963out"),
            ("p", "dbOwner"),
            ("p", "read"),
        ]
        assert _role_pairs(user) == want
        admin.command("grantRolesToUser", "rm963", roles=[{"role": "dbAdmin", "db": "p"}])
        assert _role_pairs(user) == [*want[:3], ("p", "dbAdmin"), *want[3:]]
        admin.command("revokeRolesFromUser", "rm963", roles=["rm963out"])
        assert _role_pairs(user) == [("p", "dbAdmin"), ("p", "dbOwner")]
    finally:
        user.close()
        admin.command("dropUser", "rm963")
        admin.command("dropRole", "rm963out")
        admin.command("dropRole", "rm963in")


@pytest.mark.backlog_fixed("RM-964")
def test_connection_status_needs_no_login(tmp_path: Any) -> None:
    """mongod 8.2.11 (`--auth`, measured 2026-12-01) answers
    `connectionStatus` before any login, everything empty. This server
    refused it (13)."""
    with auth_rust(tmp_path) as (host, port):
        anon = pymongo.MongoClient(host=host, port=port, directConnection=True)
        got = mongo_answer(
            lambda: anon.admin.command("connectionStatus", showPrivileges=True)["authInfo"]
        )
        anon.close()
    assert got == (
        "ok",
        {
            "authenticatedUsers": [],
            "authenticatedUserRoles": [],
            "authenticatedUserPrivileges": [],
        },
    )


@pytest.mark.backlog_fixed("RM-965")
def test_commands_open_before_login(tmp_path: Any) -> None:
    """mongod 8.2.11 (`--auth`, measured 2026-12-01), before any login:
    `buildInfo` (with `buildInfoAuthMode` at its default, `requiresAuth`)
    and `whatsmyuri` are refused with 13, and `listCommands` answers."""
    with auth_rust(tmp_path) as (host, port):
        anon = pymongo.MongoClient(host=host, port=port, directConnection=True)
        got = {
            name: mongo_answer(lambda name=name: anon.admin.command(name)["ok"])[:2]
            for name in ("buildInfo", "whatsmyuri", "listCommands")
        }
        anon.close()
    assert got == {"buildInfo": ("err", 13), "whatsmyuri": ("err", 13), "listCommands": ("ok", 1.0)}


@pytest.mark.backlog_fixed("RM-926")
def test_host_info_extra_fields(rust_mongo: Any, mongod: Any) -> None:
    """`hostInfo.extra` has mongod 8.2.11's fields on macOS, in its order,
    with its types and values (`scheduler`, the `kern.sched` sysctl, was
    missing). Linux: `test_rm_926_host_info_linux.py`."""
    only_on("darwin", why="scheduler is a macOS field")
    want = mongod.admin.command("hostInfo")["extra"]
    got = rust_mongo.admin.command("hostInfo")["extra"]
    assert [(k, type(v), v) for k, v in got.items()] == [(k, type(v), v) for k, v in want.items()]


@pytest.mark.backlog_fixed("RM-927")
def test_index_stats_counts_the_trials_winner(rust_mongo: Any, mongod: Any) -> None:
    """`find({a: 1, b: 6})` over indexes on each field: mongod counts the
    index whose plan won the trial, `b_1`. This server counted `a_1`."""

    def run(client: Any) -> list:
        db = _fresh(client, "rm040tr")
        db.c.insert_many([{"a": i % 10, "b": i, "s": "x" * 200} for i in range(2000)])
        db.c.create_index("a")
        db.c.create_index("b")
        for _ in range(5):
            list(db.c.find({"a": 1, "b": 6}))
        return sorted(
            (s["name"], s["accesses"]["ops"]) for s in db.c.aggregate([{"$indexStats": {}}])
        )

    want = run(mongod)
    assert want == [("_id_", 0), ("a_1", 0), ("b_1", 5)]
    assert run(rust_mongo) == want


_CONTESTED = {"a": 1, "b": 6}

# What each command runs; its filter is contested by `a_1` and `b_1`.
_CONTESTED_COMMANDS: dict[str, Any] = {
    "find": lambda c: list(c.find(_CONTESTED)),
    "find, no match": lambda c: list(c.find({"a": 1, "b": 7})),
    "find, sorted": lambda c: list(c.find(_CONTESTED).sort("s", 1)),
    "find, a walk of the sort": lambda c: list(c.find({"a": 1}).sort("b", 1).limit(3)),
    "find, hinted": lambda c: list(c.find(_CONTESTED).hint("a_1")),
    "find, $or": lambda c: list(c.find({"$or": [_CONTESTED, {"c": 3}]})),
    "find, $or, one index twice": lambda c: list(
        c.find({"$or": [{"a": 1}, {"b": 2}, {"a": 3, "s": "q"}]})
    ),
    "count": lambda c: c.database.command("count", "c", query=_CONTESTED),
    "distinct": lambda c: c.distinct("s", _CONTESTED),
    "aggregate": lambda c: list(c.aggregate([{"$match": _CONTESTED}])),
    "aggregate, sorted": lambda c: list(c.aggregate([{"$match": _CONTESTED}, {"$sort": {"s": 1}}])),
    "aggregate, $group": lambda c: list(
        c.aggregate([{"$match": _CONTESTED}, {"$group": {"_id": "$s"}}])
    ),
    "update one": lambda c: c.update_one(_CONTESTED, {"$inc": {"z": 1}}),
    "update many": lambda c: c.update_many(_CONTESTED, {"$inc": {"z": 1}}),
    "update, sorted": lambda c: c.update_one(_CONTESTED, {"$inc": {"z": 1}}, sort={"s": 1}),
    "update, three statements": lambda c: c.database.command(
        "update",
        "c",
        updates=[
            {"q": _CONTESTED, "u": {"$inc": {"z": 1}}},
            {"q": {"a": 2, "b": 12}, "u": {"$inc": {"z": 1}}, "multi": True},
            {"q": {"a": 2}, "u": {"$inc": {"z": 1}}},
        ],
    ),
    "delete one": lambda c: c.delete_one(_CONTESTED),
    "delete many": lambda c: c.delete_many(_CONTESTED),
    "findAndModify": lambda c: c.find_one_and_update(_CONTESTED, {"$inc": {"z": 1}}),
    "findAndModify, sorted": lambda c: c.find_one_and_update(
        _CONTESTED, {"$inc": {"z": 1}}, sort=[("s", 1)]
    ),
    "findAndModify, upsert": lambda c: c.find_one_and_update(
        {"a": 1, "b": 7}, {"$inc": {"z": 1}}, upsert=True
    ),
}


@pytest.mark.backlog_fixed("RM-927")
@pytest.mark.parametrize("name", _CONTESTED_COMMANDS)
def test_index_stats_count_each_commands_winner(rust_mongo: Any, mongod: Any, name: str) -> None:
    """Every command counts the index of the plan it ran, through the trial
    and, by its third run, the plan cache (a deleted document's is a trial
    over nothing)."""

    def run(client: Any) -> dict:
        c = _fresh(client, "rm927").c
        c.insert_many(
            [
                {"a": i % 10, "b": i + 5 * (i % 10 == 1), "c": i % 50, "s": "x" * 20}
                for i in range(2000)
            ]
        )
        for key in "abc":
            c.create_index(key)
        for _ in range(3):
            _CONTESTED_COMMANDS[name](c)
        return {s["name"]: s["accesses"]["ops"] for s in c.aggregate([{"$indexStats": {}}])}

    want = run(mongod)
    assert sum(want.values()) > 0
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-968")
@pytest.mark.parametrize("index", ["a_1", "b_1"])
@pytest.mark.parametrize("command", ["find", "aggregate", "aggregate, whole"])
def test_dropping_the_trials_winner_kills_its_cursor(
    rust_mongo: Any, mongod: Any, command: str, index: str
) -> None:
    """Dropping the index an open cursor's plan reads (`b_1`, the trial's
    winner) ends the cursor with 175, and dropping another leaves it. This
    server had them the wrong way round: it killed the cursor for `a_1`,
    and for `b_1` ended it early with no error, 139 documents short."""

    def run(client: Any) -> tuple:
        c = _fresh(client, "rm968").c
        c.insert_many([{"a": i % 2, "b": i % 100, "s": "x"} for i in range(4000)])
        c.create_index("a")
        c.create_index("b")
        query = {"a": 1, "b": {"$in": [1, 3, 5, 7, 9, 11]}}
        pipeline: list = [{"$match": query}]
        if command == "aggregate, whole":
            pipeline.append({"$lookup": {"from": "none", "pipeline": [], "as": "z"}})
        if command == "find":
            cursor = c.find(query, batch_size=2)
        else:
            cursor = c.aggregate(pipeline, batchSize=2)
        next(cursor)
        c.drop_index(index)
        try:
            return ("read", len(list(cursor)))
        except pymongo.errors.OperationFailure as e:
            return ("error", e.code)

    want = run(mongod)
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-966")
def test_index_stats_count_a_sub_pipelines_reads(rust_mongo: Any, mongod: Any) -> None:
    """A `$lookup`'s or a `$unionWith`'s reads were not counted; they now
    count the index they use, as mongod 8.2.11 does."""

    def lookup(**spec: Any) -> list:
        first = {"$match": {"_id": {"$lt": 3}}}
        return [first, {"$lookup": {"from": "d", "as": "z", **spec}}]

    on_a = [{"$match": {"a": 1}}]
    correlated = [{"$match": {"$expr": {"$eq": ["$a", "$$q"]}}}]
    fields = lookup(localField="a", foreignField="a")
    pipelines = [
        lookup(pipeline=on_a),
        lookup(let={"q": "$a"}, pipeline=correlated),
        fields,
        [{"$_internalInhibitOptimization": {}}, *fields],
        [{"$unionWith": {"coll": "d", "pipeline": on_a}}],
    ]

    def run(client: Any) -> list:
        out = []
        for pipeline in pipelines:
            db = _fresh(client, "rm966")
            for c in (db.c, db.d):
                c.insert_many([{"_id": i, "a": i % 10} for i in range(500)])
                c.create_index("a")
            list(db.c.aggregate(pipeline))
            stats = db.d.aggregate([{"$indexStats": {}}])
            out.append({s["name"]: s["accesses"]["ops"] for s in stats}["a_1"])
        return out

    want = run(mongod)
    assert want == [1, 3, 1, 3, 1]
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-967")
def test_a_contested_distinct_is_cached(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 keeps a contested `distinct`'s plan in its plan cache,
    active from the second run. This server ranked the candidates past the
    cache and left no entry."""

    def run(client: Any) -> list:
        c = _fresh(client, "rm967").c
        c.insert_many([{"a": i % 10, "b": i + 5 * (i % 10 == 1)} for i in range(500)])
        c.create_index("a")
        c.create_index("b")
        out = []
        for _ in range(2):
            c.distinct("s", _CONTESTED)
            entries = c.aggregate([{"$planCacheStats": {}}])
            out.append([(e["createdFromQuery"], e["isActive"]) for e in entries])
        return out

    want = run(mongod)
    assert [[active for _, active in entries] for entries in want] == [[False], [True]]
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-969")
def test_a_writes_operation_time_is_its_own(rust_mongo: Any, mongod_rs: Any) -> None:
    """A write's `operationTime` is its own oplog entry's time while other
    clients write (mongod 8.2.11): a change stream started there sees it.
    This server answered its clock, which other clients' writes had moved
    on."""

    def run(client: Any) -> int:
        db = _fresh(client, "rmoptime")
        db.create_collection("c")
        stop = threading.Event()

        def others(name: str) -> None:
            while not stop.is_set():
                db[name].insert_one({})

        threads = [threading.Thread(target=others, args=(f"o{i}",)) for i in range(4)]
        for t in threads:
            t.start()
        told = {}
        try:
            for i in range(300):
                reply = db.command("insert", "c", documents=[{"_id": i}])
                told[i] = reply["operationTime"]
        finally:
            stop.set()
            for t in threads:
                t.join()
        entries = client.local["oplog.rs"].find({"ns": "rmoptime.c", "op": "i"})
        logged = {e["o"]["_id"]: e["ts"] for e in entries}
        assert len(logged) == 300
        return sum(told[i] != logged[i] for i in told)

    want = run(mongod_rs)
    assert want == 0
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-928")
def test_list_catalog_multikey(rust_mongo: Any, mongod: Any) -> None:
    """`$listCatalog` has each index's `multikeyPaths`, and a geo index once
    multikey stays so when its documents are gone. This server had no paths, and read a geo index's
    flag from the documents there were."""

    def run(client: Any) -> list:
        db = _fresh(client, "rm040mk")
        db.c.create_index([("l", "2dsphere")])
        line = {"type": "LineString", "coordinates": [[0, 0], [40, 40]]}
        db.c.insert_one({"l": line})
        db.c.delete_many({})
        entry = next(db.c.aggregate([{"$listCatalog": {}}]))
        return [(i["multikey"], i.get("multikeyPaths")) for i in entry["md"]["indexes"]]

    want = run(mongod)
    assert want == [(False, {"_id": b"\x00"}), (True, {"l": b"\x01"})]
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-928")
def test_list_catalog_idents(rust_mongo: Any, mongod_rs: Any) -> None:
    """`$listCatalog` names idents without WiredTiger's `table:`, the
    oplog's among them. This server's began with it, and the oplog had
    none."""

    def run(client: Any) -> tuple:
        db = _fresh(client, "rm040id")
        db.c.insert_one({})
        entry = next(db.c.aggregate([{"$listCatalog": {}}]))
        oplog = [
            e for e in client.admin.aggregate([{"$listCatalog": {}}]) if e["ns"] == "local.oplog.rs"
        ]
        idents = [entry["ident"], *entry["idxIdent"].values()]
        return [i.split("-")[0] for i in idents], ["ident" in e for e in oplog]

    want = run(mongod_rs)
    assert want == (["collection", "index"], [True])
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-928")
def test_list_catalog_order(rust_mongo: Any, mongod: Any) -> None:
    """`$listCatalog` lists collections in creation order. This server
    listed them by database and then name."""

    def run(client: Any) -> list:
        names = ["rm040o_m", "rm040o_z", "rm040o_a"]
        for name in names:
            client.drop_database(name)
        for name in names:
            client[name].c.insert_one({})
        return [
            e["ns"]
            for e in client.admin.aggregate([{"$listCatalog": {}}])
            if e["ns"].startswith("rm040o_")
        ]

    want = run(mongod)
    assert want == ["rm040o_m.c", "rm040o_z.c", "rm040o_a.c"]
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-1060")
def test_coll_mod_sets_a_clustered_collections_ttl(rust_mongo: Any, mongod_rs: Any) -> None:
    """`collMod` sets, changes and turns off a clustered collection's own
    TTL, refuses a string but "off", and logs what it was (8.2.11). This
    server answered `ok` and changed nothing."""

    def run(client: Any) -> list:
        db = _fresh(client, "rm1060")
        db.command("create", "c", clusteredIndex={"key": {"_id": 1}, "unique": True})
        out = []
        for value in (5, "off", "off", 7, "bad"):
            got = mongo_answer(
                lambda v=value: db.command("collMod", "c", expireAfterSeconds=v)["ok"]
            )
            options = next(db.list_collections())["options"]
            out.append((got, options.get("expireAfterSeconds")))
        logged = client.local["oplog.rs"].find({"ns": "rm1060.$cmd", "o.collMod": "c"})
        for entry in logged.sort("$natural", 1):
            old = entry["o2"]["collectionOptions_old"]
            out.append((entry["o"], "expireAfterSeconds" in old, old.get("expireAfterSeconds")))
        return out

    want = run(mongod_rs)
    assert [ttl for _, ttl in want[:5]] == [5, None, None, 7, 7]
    assert [old for *_, old in want[5:]] == [None, 5, None, None]
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-1060")
def test_a_clustered_ttl_turned_off_expires_nothing(rust_mongo: Any, mongod: Any) -> None:
    """A clustered collection's documents stay once `collMod` has turned its
    TTL off, and go once it has set one (8.2.11). Until RM-1060 they went on
    expiring, and one set by `collMod` expired none."""

    def run(client: Any) -> tuple:
        db = _fresh(client, "rm1060ttl")
        clustered = {"key": {"_id": 1}, "unique": True}
        db.command("create", "off", clusteredIndex=clustered, expireAfterSeconds=3600)
        db.command("create", "on", clusteredIndex=clustered)
        db.command("collMod", "off", expireAfterSeconds="off")
        db.command("collMod", "on", expireAfterSeconds=3600)
        old = datetime.datetime(2020, 1, 1)
        db.off.insert_one({"_id": old})
        db.on.insert_one({"_id": old})
        before = client.admin.command("getParameter", 1, ttlMonitorSleepSecs=1)
        client.admin.command("setParameter", 1, ttlMonitorSleepSecs=1)
        try:
            # The pass that empties `on` may not have reached `off`: wait
            # for two more.
            deadline = time.monotonic() + 90
            while db.on.count_documents({}) and time.monotonic() < deadline:
                time.sleep(0.2)
            passes = client.admin.command("serverStatus")["metrics"]["ttl"]["passes"]
            while time.monotonic() < deadline:
                if client.admin.command("serverStatus")["metrics"]["ttl"]["passes"] >= passes + 2:
                    break
                time.sleep(0.2)
            else:
                pytest.fail("the TTL monitor did not make two more passes")
        finally:
            seconds = before["ttlMonitorSleepSecs"]
            client.admin.command("setParameter", 1, ttlMonitorSleepSecs=seconds)
        return db.off.count_documents({}), db.on.count_documents({})

    want = run(mongod)
    assert want == (1, 0)
    assert run(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-1061")
def test_catalog_rows_are_mongods(rust_mongo: Any, mongod_rs: Any) -> None:
    """A catalog row has mongod 8.2.11's options (its order, `uuid` first,
    none at its default), the `_id` index its collection's collation, and
    its fields where mongod's last write put them; views follow in creation
    order. `listCollections` has the same options. This server's rows held
    the options as they were given or stored, and no collation."""

    def run(client: Any) -> list:
        for name in ("rm1061_z", "rm1061_a"):
            client.drop_database(name)
        db = client["rm1061_z"]
        clustered = {"key": {"_id": 1}, "unique": True}
        db.command(
            "create",
            "all",
            collation={"locale": "fr"},
            validationAction="warn",
            validator={"a": 1},
            indexOptionDefaults={"storageEngine": {"wiredTiger": {}}},
            storageEngine={"wiredTiger": {}},
            changeStreamPreAndPostImages={"enabled": True},
            max=5,
            size=8192,
            capped=True,
        )
        db.command(
            "create", "off", validator={"a": 1}, changeStreamPreAndPostImages={"enabled": True}
        )
        db.command("collMod", "off", validator={}, changeStreamPreAndPostImages={"enabled": False})
        db.command("create", "clustered", clusteredIndex=clustered, expireAfterSeconds=5)
        db.command("create", "modified", clusteredIndex=clustered, expireAfterSeconds=5)
        db.command("collMod", "modified", expireAfterSeconds="off")
        db.command("create", "from", clusteredIndex=clustered)
        db["from"].rename("renamed")
        db.command("create", "from2")
        db.from2.rename("indexed")
        db.indexed.create_index("a")
        db.command("createIndexes", "indexed", indexes=[{"key": {"b": 1}, "name": "b", "v": 1}])
        for name in ("zv", "av"):
            db.command("create", name, viewOn="all", pipeline=[])
        client["rm1061_a"].command("create", "v", viewOn="c", pipeline=[])
        out: list = []
        for entry in client.admin.aggregate([{"$listCatalog": {}}]):
            if not entry["db"].startswith("rm1061_"):
                continue
            md = entry.get("md", {})
            options = [(k, v) for k, v in md.get("options", {}).items() if k != "uuid"]
            specs = [list(i["spec"].items()) for i in md.get("indexes", [])]
            out.append((entry["ns"], list(entry), list(md.get("options", {})), options, specs))
        listed = sorted(db.list_collections(), key=lambda c: c["name"])
        return [*out, [(c["name"], list(c["options"].items())) for c in listed]]

    want = run(mongod_rs)
    assert [row[0] for row in want[-4:-1]] == ["rm1061_z.zv", "rm1061_z.av", "rm1061_a.v"]
    assert run(rust_mongo) == want
