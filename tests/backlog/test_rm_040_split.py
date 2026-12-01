"""Gap tests for the items RM-040 was split into (Joe, 2026-11-16), each
measured against mongod 8.2.11 on 2026-11-30."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import only_on
from tests.backlog.test_rm_057_084 import _login, auth_rust

pymongo = pytest.importorskip("pymongo")


def _fresh(client: Any, name: str) -> Any:
    client.drop_database(name)
    return client[name]


@pytest.mark.backlog("RM-922")
def test_sizes_are_the_tables_bytes_on_disk(rust_mongo: Any, mongod: Any) -> None:
    """After a checkpoint mongod's `storageSize` and index sizes are whole
    4096-byte blocks of each table's file, the compressed records smaller
    than `size`, and `dbStats` sums them."""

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


@pytest.mark.backlog("RM-924")
def test_latency_stats_count_operations(rust_mongo: Any, mongod: Any) -> None:
    """`latencyStats` counts a collection's reads and writes, and has a
    `transactions` section."""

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


@pytest.mark.backlog("RM-925")
def test_connection_status_lists_a_users_privileges(tmp_path: Any) -> None:
    """mongod 8.2.11 (`--auth`, measured 2026-11-30) lists what a
    `readWrite` user may do, `find` and `insert` among it, on the role's
    database and on its `system.js`."""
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


@pytest.mark.backlog_fixed("RM-926")
def test_host_info_extra_fields(rust_mongo: Any, mongod: Any) -> None:
    """`hostInfo.extra` has mongod 8.2.11's fields on macOS, in its order,
    with its types and values (`scheduler`, the `kern.sched` sysctl, was
    missing). Linux: `test_rm_926_host_info_linux.py`."""
    only_on("darwin", why="scheduler is a macOS field")
    want = mongod.admin.command("hostInfo")["extra"]
    got = rust_mongo.admin.command("hostInfo")["extra"]
    assert [(k, type(v), v) for k, v in got.items()] == [(k, type(v), v) for k, v in want.items()]


@pytest.mark.backlog("RM-927")
def test_index_stats_counts_the_trials_winner(rust_mongo: Any, mongod: Any) -> None:
    """`find({a: 1, b: 6})` over indexes on each field: mongod counts the
    index whose plan won the trial, `b_1`."""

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


@pytest.mark.backlog("RM-928")
def test_list_catalog_multikey(rust_mongo: Any, mongod: Any) -> None:
    """`$listCatalog` has each index's `multikeyPaths`, and a geo index once
    multikey stays so when its documents are gone."""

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


@pytest.mark.backlog("RM-928")
def test_list_catalog_idents(rust_mongo: Any, mongod_rs: Any) -> None:
    """`$listCatalog` names idents without WiredTiger's `table:`, the
    oplog's among them."""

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


@pytest.mark.backlog("RM-928")
def test_list_catalog_order(rust_mongo: Any, mongod: Any) -> None:
    """`$listCatalog` lists collections in creation order."""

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
