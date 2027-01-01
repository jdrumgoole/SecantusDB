"""A store that goes from `secantusd-mdb` to a standalone mongod and back
(8.2.11, 2027-01-01). A standalone mongod writes no oplog, so nothing in the
oplog says it had the store: its new collections were dropped as the store
opened again, its new indexes and views were not seen, and mongod then
refused a store whose `config.system.sessions` had lost its table."""

from __future__ import annotations

import shutil
import subprocess
import time
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import pymongo
import pytest

from tests.backlog.conftest import RS_BINARY, SPAWN_KWARGS, rust_mongo_server
from tests.backlog.test_rm_storage_model import (
    _comparable,
    _mongod_answers,
    _mongod_standalone_on,
    _stop_mongod,
    _store_contents,
)
from tests.server_pipes import watch_server

_J = pymongo.WriteConcern(j=True)
_ALONE = ("--standalone",)


@contextmanager
def _mongod(store: Path) -> Iterator[Any]:
    proc, client = _mongod_standalone_on(store)
    try:
        assert client is not None, "mongod refused the store (see its log beside the store)"
        with _mongod_answers(store):
            yield client
    finally:
        _stop_mongod(proc, client)


def _served(client: Any) -> tuple[Any, Any]:
    """What `app` holds, and each namespace's options."""
    return (
        _comparable({k: v for k, v in _store_contents(client).items() if k.startswith("app.")}),
        {i["name"]: (i["type"], i["options"]) for i in client.app.list_collections()},
    )


def _write(client: Any) -> None:
    client.app.keep.insert_many([{"_id": i, "t": i} for i in range(3)])
    client.app.keep.create_index("t", name="t_1")
    client.app.keep.create_index("u", name="u_1")
    client.app.still.insert_one({"_id": 1, "t": 1})
    client.app.still.create_index("t", name="t_1")
    client.app.command("create", "seen", viewOn="keep", pipeline=[])
    client.app.get_collection("gone", write_concern=_J).insert_one({"_id": 1})


@pytest.mark.parametrize(
    ("mode", "stop"),
    [((), "clean"), (_ALONE, "clean"), (_ALONE, "killed")],
    ids=["member", "standalone", "killed standalone"],
)
@pytest.mark.parametrize("change", ["everything", "a write alone", "a view alone"])
def test_what_a_standalone_mongod_wrote_is_kept(
    tmp_path: Path, mode: tuple[str, ...], stop: str, change: str
) -> None:
    written = tmp_path / "written"
    store = tmp_path / "store"
    with rust_mongo_server(written, *mode) as client:
        _write(client)
        if stop == "killed":
            # The files as they stand are what a kill leaves.
            shutil.copytree(written, store)
    if stop == "clean":
        written.rename(store)
    with _mongod(store) as mongod:
        if change != "a view alone":
            # An array: the index on `t` becomes multikey.
            mongod.app.still.insert_one({"_id": 2, "t": [1, 2, 3]})
        if change != "a write alone":
            mongod.app.command("create", "view", viewOn="keep", pipeline=[{"$match": {"t": 1}}])
        if change == "everything":
            mongod.app.made.insert_many([{"_id": i, "x": i % 2} for i in range(5)])
            mongod.app.made.create_index("x", name="x_1")
            mongod.app.keep.drop_index("u_1")
            mongod.app.keep.create_index("v", name="v_1")
            mongod.app.command("collMod", "keep", validator={"t": {"$exists": True}})
            mongod.app.gone.drop()
        served = _served(mongod)
        # mongod's own fast counts are estimates after a kill.
        counts = {n: mongod.app[n].count_documents({}) for n in served[1]}
        del counts["seen"]
        counts.pop("view", None)
    for _ in range(2):
        with rust_mongo_server(store, *mode) as rust:
            assert _served(rust) == served
            assert {n: rust.app[n].estimated_document_count() for n in counts} == counts
            if change != "a view alone":
                found = rust.app.still.find({"t": {"$gt": 1}}, hint="t_1")
                assert [d["_id"] for d in found] == [2]
            rust.app.still.insert_one({"t": 0})
            served = _served(rust)
            counts["still"] += 1
        with _mongod(store) as mongod:
            assert _served(mongod) == served


def test_a_killed_member_and_a_standalone_mongod_both_keep_their_writes(tmp_path: Path) -> None:
    """A killed member's writes since its last checkpoint are in its oplog
    alone: a standalone mongod does not replay it and sees none of them, and
    the member's next start does, as mongod's own does, beside what the
    standalone wrote."""
    written, store = tmp_path / "written", tmp_path / "store"
    with rust_mongo_server(written) as client:
        _write(client)
        shutil.copytree(written, store)
    with _mongod(store) as mongod:
        assert mongod.app.list_collection_names() == []
        mongod.app.made.insert_one({"_id": 1, "x": 1})
        mongod.app.made.create_index("x", name="x_1")
    with rust_mongo_server(store) as rust:
        found = {n: rust.app[n].count_documents({}) for n in rust.app.list_collection_names()}
        assert found == {
            "gone": 1, "keep": 3, "made": 1, "seen": 3, "still": 1, "system.views": 1,
        }  # fmt: skip
        assert sorted(rust.app.keep.index_information()) == ["_id_", "t_1", "u_1"]
        assert sorted(rust.app.made.index_information()) == ["_id_", "x_1"]


@pytest.mark.parametrize("mode", [(), _ALONE], ids=["member", "standalone"])
def test_a_killed_store_opens_whatever_options_its_indexes_have(
    tmp_path: Path, mode: tuple[str, ...]
) -> None:
    """After a kill the store is compared with MongoDB's catalog, where an
    option this server only keeps would stop it from opening a store MongoDB
    wrote. In its own store it is no reason to."""
    engine = {"wiredTiger": {"configString": "block_compressor=zlib"}}
    with rust_mongo_server(tmp_path / "written", *mode) as rust:
        rust.app.command("create", "c", storageEngine=engine)
        specs: list[dict[str, Any]] = [
            {"storageEngine": engine},
            {"prepareUnique": True},
            {"language_override": "x"},
            {"min": 1, "max": 2, "bits": 20},
            {"finestIndexedLevel": 4},
            {"bucketSize": 3},
            {"background": True},
        ]
        for i, options in enumerate(specs):
            index = {"key": {f"f{i}": 1}, "name": f"i{i}", **options}
            rust.app.command("createIndexes", "c", indexes=[index])
        # And a time series', which are kept on its buckets too.
        rust.app.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
        fr, low = {"locale": "fr"}, {"x": {"$lt": 9}}
        of_ts: list[dict[str, Any]] = [
            {"key": {"x": 1}, "name": "x"},
            {"key": {"y": -1}, "name": "y", "partialFilterExpression": low},
            {"key": {"m.a": 1}, "name": "fr", "collation": fr, "hidden": True},
            {
                "key": {"t": 1},
                "name": "ttl",
                "expireAfterSeconds": 10**9,
                "partialFilterExpression": {"m": 1},
            },
        ]
        rust.app.command("createIndexes", "ts", indexes=of_ts)
        bounds = {"control.min.z": 1, "control.max.z": 1}
        raw = {"key": bounds, "name": "z", "partialFilterExpression": {"meta": {"$gt": 1}}}
        rust.app.command("createIndexes", "ts", indexes=[raw], rawData=True)
        rust.app.get_collection("c", write_concern=_J).insert_one({"_id": 1, "f0": 1})
        served = _served(rust)
        # Into the files: what follows a checkpoint a member replays.
        rust.admin.command("fsync")
        # A time series' own tables, which hold nothing, go after a checkpoint.
        files, since = None, time.monotonic()
        while time.monotonic() - since < 2:
            now = sorted(f.name for f in (tmp_path / "written").glob("*.wt"))
            if now != files:
                files, since = now, time.monotonic()
            time.sleep(0.1)
        shutil.copytree(tmp_path / "written", tmp_path / "killed")
    again = shutil.copytree(tmp_path / "killed", tmp_path / "again")
    with rust_mongo_server(tmp_path / "killed", *mode) as rust:
        assert _served(rust) == served
    # Nor does it say that another server wrote the store.
    log = tmp_path / "log"
    with log.open("w") as out:
        args = [str(RS_BINARY), "--port", "0", "--storage-path", str(again), *mode]
        proc = subprocess.Popen(args, stdout=out, stderr=subprocess.STDOUT, **SPAWN_KWARGS)
        watch_server(proc, again)
        try:
            deadline = time.monotonic() + 30
            while "listening on" not in log.read_text() and time.monotonic() < deadline:
                assert proc.poll() is None, log.read_text()
                time.sleep(0.05)
        finally:
            proc.terminate()
            proc.wait(30)
    assert "listening on" in log.read_text()
    assert "another server" not in log.read_text()
