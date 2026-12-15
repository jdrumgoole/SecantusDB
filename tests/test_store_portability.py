"""A store moves between platforms (`tasks/plan-windows-mdb.md`, Phase 4).

The one on-disk format is mongod 8.2's own, and a mongod store moves between
mongod's platforms. The hand-off tests (`tests/backlog/test_rm_storage_model.py`)
prove a store moves between `secantusd-mdb` and mongod on ONE machine; this
file proves it moves between machines: a store `secantusd-mdb` writes on Linux
opens on Windows and macOS, and the reverse, under `secantusd-mdb` and under
mongod 8.2.11.

It runs in two halves, on different machines:

- `test_write_stores_for_other_platforms` runs where
  `SECANTUS_PORTABLE_STORE_OUT` names a directory. It writes two stores
  there, each with a `manifest.bson` of what the server served:
  `clean`, phase 0b's scenario (every collection and index kind, capped,
  clustered, time series, pre-images, a view, a user and a role, a drop, a
  rename, a transaction; `tools/probes/mongod_store_layout.py`) and a change
  stream's resume token, stopped cleanly; and `killed`, journaled writes
  acknowledged by a `--standalone` server that is then killed
  (`TerminateProcess` on Windows, `SIGKILL` elsewhere), so the next open
  replays a journal another platform wrote.
- `test_a_store_from_another_platform` runs where `SECANTUS_PORTABLE_STORES`
  names a directory holding such writes, one subdirectory per platform. Each
  store written on ANOTHER platform is opened, on a copy, by this platform's
  `secantusd-mdb`, and, on another copy, by mongod 8.2.11 when one is on
  `PATH`: every document and every index walk reads as the writer served it,
  `validate({full: true})` is clean, the change stream resumes from the
  writer's token, and every acknowledged write of the killed store is there
  once. `SECANTUS_PORTABLE_EXPECT` (comma-separated platform labels) names
  the platforms whose stores must be there, so a store that never arrived
  fails rather than going unchecked.

CI's `store-portability` job runs the second half on Linux, Windows and
macOS against the stores the `storage-engine` job wrote on all three, on the
weekly cron and a dispatch (the runs where that job has all three).
"""

from __future__ import annotations

import os
import platform
import re
import shutil
import sys
from pathlib import Path
from typing import Any

import bson
import pymongo
import pytest

from tests.backlog.conftest import rust_mongo_server
from tests.backlog.test_rm_storage_model import (
    _KINDS_NOT_MONGODS,
    SECANTUS_SET,
    _assert_no_findings,
    _killed_secantus_store,
    _mongod_answers,
    _mongod_on,
    _stop_mongod,
    _store_contents,
    _until_primary,
    _validation_findings,
    _wait_primary,
)
from tests.mongod_reference import MONGOD

#: This platform's label: the subdirectory its stores are written to.
HERE = {"win32": "windows", "darwin": "macos"}.get(sys.platform, sys.platform)
LABEL = f"{HERE}-{platform.machine().lower()}"

_OUT = os.environ.get("SECANTUS_PORTABLE_STORE_OUT")
_IN = os.environ.get("SECANTUS_PORTABLE_STORES")
_EXPECT = [p for p in os.environ.get("SECANTUS_PORTABLE_EXPECT", "").split(",") if p]

#: Acknowledged, journaled writes the killed store holds.
_KILLED_WRITES = 200


def _plain(value: Any) -> Any:
    """`value` as BSON round-trips it: tuples as lists, so a manifest read
    back compares equal to the answer it recorded."""
    return bson.decode(bson.encode({"v": value}))["v"]


# ------------------------------------------------------------- writing --


@pytest.mark.skipif(not _OUT, reason="writes stores only where SECANTUS_PORTABLE_STORE_OUT is set")
def test_write_stores_for_other_platforms() -> None:
    """Write the `clean` and `killed` stores, with their manifests, under
    `$SECANTUS_PORTABLE_STORE_OUT/<platform>/`."""
    from tools.probes.mongod_store_layout import run_scenario

    root = Path(str(_OUT)) / LABEL
    shutil.rmtree(root, ignore_errors=True)

    clean = root / "clean"
    store = clean / "store"
    with rust_mongo_server(store) as client:
        steps = run_scenario(client, strict=False)
        # As test_mongod_opens_the_phase_0b_store: the text index is refused
        # by name, and the kinds mongod keys differently are dropped.
        assert [s.split(":")[0] for s in steps if s.startswith("FAILED")] == [
            "FAILED kinds",
        ], steps
        for name in _KINDS_NOT_MONGODS:
            client["app"]["kinds"].drop_index(name)
        with client["app"]["c"].watch() as stream:
            client["app"]["c"].insert_one({"_id": 500, "a": 1, "b": "x500"})
            token = next(stream)["_id"]
        client["app"]["c"].insert_one({"_id": 501, "a": 2, "b": "x501"})
        client["app"]["c"].update_one({"_id": 501}, {"$set": {"a": 3}})
        served = _store_contents(client)
        namespaces = [
            [db, info["name"]]
            for db in client.list_database_names()
            for info in client[db].list_collections()
            if info.get("type") != "view"
        ]
        port = client.address[1]
    (clean / "manifest.bson").write_bytes(
        bson.encode(
            {
                "writer": LABEL,
                "port": port,
                "served": _plain(served),
                "namespaces": namespaces,
                "token": token,
            }
        )
    )

    killed = root / "killed"

    def setup(c: pymongo.MongoClient) -> None:
        coll = c.app.get_collection("c", write_concern=pymongo.WriteConcern(w=1, j=True))
        for i in range(_KILLED_WRITES):
            coll.insert_one({"_id": i, "v": f"w{i}"})
        coll.update_one({"_id": 0}, {"$set": {"v": "updated"}})

    _killed_secantus_store(killed / "store", setup, "--standalone")
    (killed / "manifest.bson").write_bytes(bson.encode({"writer": LABEL}))


# ------------------------------------------------------------- reading --


def _foreign() -> list[tuple[str, str]]:
    """(writer label, store kind) for each store written on another platform."""
    if not _IN:
        return []
    return sorted(
        (d.name, kind)
        for d in Path(_IN).iterdir()
        if d.is_dir() and d.name != LABEL
        for kind in ("clean", "killed")
        if (d / kind / "manifest.bson").is_file()
    )


@pytest.mark.skipif(
    not _IN, reason="reads stores only where SECANTUS_PORTABLE_STORES names other platforms' stores"
)
def test_the_expected_platforms_wrote_stores() -> None:
    """Each platform `SECANTUS_PORTABLE_EXPECT` names, other than this one,
    left both stores: a missing one is a failure, never an unchecked pass."""
    wanted = {(p, k) for p in _EXPECT if not p.startswith(HERE + "-") for k in ("clean", "killed")}
    assert wanted, "SECANTUS_PORTABLE_EXPECT names no other platform"
    assert wanted <= set(_foreign()), f"missing: {sorted(wanted - set(_foreign()))}"


#: The stores to open, or one skipped case saying there are none here.
_FOREIGN = _foreign() or [
    pytest.param("-", "-", marks=pytest.mark.skip(reason="no store from another platform"))
]


def _mongod_said(store: Path) -> str:
    """mongod's reasons from its log beside `store`: its warning, error and
    fatal lines (CI keeps no store, so the failure has to carry them)."""
    logs = sorted(store.parent.glob("mongod-*.log"))
    if not logs:
        return "(mongod wrote no log)"
    lines = logs[-1].read_text(errors="replace").splitlines()
    said = [line for line in lines if re.search(r'"s":"(W|E|F)"', line)]
    return "\n".join((said or lines)[-25:])


def _copy(src: Path, dst: Path) -> Path:
    shutil.copytree(src, dst)
    return dst


def _check_clean(client: pymongo.MongoClient, manifest: dict) -> None:
    findings = {
        f"{db}.{name}": _validation_findings(client, db, name)
        for db, name in manifest["namespaces"]
    }
    _assert_no_findings(findings)
    reread = _plain(_store_contents(client))
    served = manifest["served"]
    assert {ns: reread.get(ns) for ns in served} == served
    with client["app"]["c"].watch(resume_after=manifest["token"]) as stream:
        events = [next(stream), next(stream)]
    assert [(e["operationType"], e["documentKey"]) for e in events] == [
        ("insert", {"_id": 501}),
        ("update", {"_id": 501}),
    ]


def _check_killed(client: pymongo.MongoClient) -> None:
    docs = list(client.app.c.find({}))
    ids = [d["_id"] for d in docs]
    assert len(ids) == len(set(ids)), "a document twice"
    want = {i: f"w{i}" for i in range(_KILLED_WRITES)} | {0: "updated"}
    assert {d["_id"]: d["v"] for d in docs} == want
    check = client.app.command("validate", "c", full=True)
    assert check["valid"] and not check.get("errors"), check


@pytest.mark.parametrize(("writer", "kind"), _FOREIGN)
def test_a_store_from_another_platform_opens_under_secantusd_mdb(
    tmp_path: Path, writer: str, kind: str
) -> None:
    """This platform's `secantusd-mdb` opens the store `writer` wrote and
    serves it as the writer did."""
    src = Path(str(_IN)) / writer / kind
    manifest = bson.decode((src / "manifest.bson").read_bytes())
    store = _copy(src / "store", tmp_path / "store")
    if kind == "clean":
        with rust_mongo_server(store) as client:
            _check_clean(client, manifest)
    else:
        with rust_mongo_server(store, "--standalone") as client:
            _check_killed(client)


@pytest.mark.skipif(not MONGOD, reason="no mongod on PATH")
@pytest.mark.parametrize(("writer", "kind"), _FOREIGN)
def test_a_store_from_another_platform_opens_under_mongod(
    tmp_path: Path, writer: str, kind: str
) -> None:
    """mongod 8.2.11 on this platform opens the store `writer`'s
    `secantusd-mdb` wrote: the clean store as the set's one member, on the
    port its configuration names; the killed `--standalone` store as a new
    set, as `test_mongod_keeps_the_writes_of_a_killed_standalone_store`
    opens one on the same machine."""
    src = Path(str(_IN)) / writer / kind
    manifest = bson.decode((src / "manifest.bson").read_bytes())
    store = _copy(src / "store", tmp_path / "store")
    if kind == "clean":
        proc, client = _mongod_on(store, manifest["port"], SECANTUS_SET)
    else:
        proc, client = _mongod_on(store, None, "rs0")
    try:
        assert client is not None, f"mongod refused the store:\n{_mongod_said(store)}"
        with _mongod_answers(store):
            if kind == "clean":
                _until_primary(client)
                _check_clean(client, manifest)
            else:
                host, port = client.address or ("127.0.0.1", 0)
                _wait_primary(client, f"{host}:{port}")
                _check_killed(client)
    finally:
        _stop_mongod(proc, client)
