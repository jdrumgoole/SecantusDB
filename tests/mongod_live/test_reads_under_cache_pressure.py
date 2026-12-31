"""What another session's large transaction holds up, against a live mongod 8.2.

An open transaction whose writes pass 20% of the cache cannot have them
written out before it ends, and every write that starts then waits for it.
Reads do not: mongod reads inside WiredTiger transactions, which are asked to
wait only for a full cache. This server reads outside them, and every read --
`find`, `count`, even `listCollections` -- waited until WiredTiger rolled the
transaction back, about 89 seconds (`cmake/patch_wt_read_cache_wait.py`).

A write out of `maxTimeMS` when its wait ends then answers as mongod's does:
one that has a single step left finishes, and one with more is interrupted
before the next, with what it had written kept.

Each test has servers of its own, with mongod's smallest cache on both.
"""

from __future__ import annotations

import os
import threading
import time
from collections.abc import Iterator
from typing import Any

import pymongo
import pytest

from tests.backlog.conftest import _replica_set, rust_mongo_server

from .conftest import same

_READS: dict[str, dict] = {
    "find": {"find": "u", "filter": {"x": 1}},
    "find in the transaction's collection": {"find": "held", "filter": {"x": 1}},
    "count": {"count": "u", "query": {"x": 1}},
    "distinct": {"distinct": "u", "key": "x"},
    "aggregate": {"aggregate": "u", "pipeline": [{"$count": "n"}], "cursor": {}},
    "explain": {"explain": {"find": "u"}, "verbosity": "executionStats"},
    "listCollections": {"listCollections": 1},
    "listIndexes": {"listIndexes": "u"},
    "collStats": {"collStats": "u"},
    "dbStats": {"dbStats": 1},
}

_EVERY = {"q": {}, "u": {"$set": {"m": 1}}, "multi": True}
_WRITES: dict[str, dict] = {
    "insert": {"insert": "w", "documents": [{"_id": i} for i in range(1, 100)]},
    "update of one": {"update": "u", "updates": [{"q": {"_id": 0}, "u": {"$set": {"m": 1}}}]},
    "update of many": {"update": "u", "updates": [_EVERY]},
    "findAndModify": {"findAndModify": "u", "query": {"_id": 5}, "update": {"$set": {"m": 1}}},
    "$out": {"aggregate": "u", "pipeline": [{"$out": "o"}], "cursor": {}},
    "$out over a collection": {"aggregate": "u", "pipeline": [{"$out": "w"}], "cursor": {}},
    "$out of nothing": {
        "aggregate": "u",
        "pipeline": [{"$match": {"nope": 1}}, {"$out": "o"}],
        "cursor": {},
    },
    "$merge": {"aggregate": "u", "pipeline": [{"$merge": "w"}], "cursor": {}},
}


@pytest.fixture
def servers(tmp_path_factory: pytest.TempPathFactory) -> Iterator[dict[str, Any]]:
    """Both servers with a 256 MB cache, `u` of 200 documents and `w` of one."""
    store = tmp_path_factory.mktemp("cache-pressure")
    theirs = _replica_set(extra_args=("--wiredTigerCacheSizeGB", "0.25"))
    with rust_mongo_server(store, "--cache-size", "256M") as ours:
        both = {"rust": ours, "mongod": next(theirs)}
        try:
            for client in both.values():
                client.drop_database("pressure")
                client.pressure.held.insert_one({"_id": 0})
                client.pressure.w.insert_one({"_id": 0})
                client.pressure.u.insert_many([{"_id": i} for i in range(200)])
            yield both
        finally:
            theirs.close()


class _Held:
    """An open transaction of about 60 MB, over the 51 MB trigger."""

    def __init__(self, client: pymongo.MongoClient) -> None:
        self.client = client

    def __enter__(self) -> _Held:
        self.session = self.client.start_session()
        self.session.start_transaction()
        for _ in range(6):
            self.client.pressure.held.insert_many(
                [{"p": os.urandom(100_000)} for _ in range(100)], session=self.session
            )
        return self

    def __exit__(self, *_: object) -> None:
        if self.session.in_transaction:
            self.session.abort_transaction()
        self.session.end_session()


def _run(client: pymongo.MongoClient, command: dict) -> dict:
    """The reply or the error, without what differs from run to run."""
    try:
        reply = client.pressure.command(command)
    except pymongo.errors.OperationFailure as e:
        reply = dict(e.details or {})
    kept = ("ok", "code", "codeName", "errmsg", "n", "nModified")
    return {k: reply[k] for k in kept if k in reply}


def test_reads_do_not_wait_for_a_held_cache(servers: dict[str, Any]) -> None:
    for name, client in servers.items():
        took: dict[str, float] = {}
        answers: dict[str, dict] = {}

        def read(
            what: str,
            command: dict,
            client: Any = client,
            took: dict = took,
            answers: dict = answers,
        ) -> None:
            start = time.monotonic()
            answers[what] = _run(client, command)
            took[what] = time.monotonic() - start

        threads = [threading.Thread(target=read, args=item) for item in _READS.items()]
        with _Held(client):
            for t in threads:
                t.start()
            deadline = time.monotonic() + 15
            for t in threads:
                t.join(max(0.0, deadline - time.monotonic()))
            late = sorted(set(_READS) - set(took))
        for t in threads:
            t.join()
        assert not late, f"{name}: still waiting after 15 s: {late}"
        assert {a["ok"] for a in answers.values()} == {1.0}, (name, answers)


@pytest.mark.parametrize("what", _WRITES)
def test_a_write_out_of_time_after_the_wait_answers_as_mongod(
    servers: dict[str, Any], what: str
) -> None:
    def outcome(client: Any) -> dict:
        got: list[tuple[dict, float]] = []

        def write() -> None:
            start = time.monotonic()
            reply = _run(client, {**_WRITES[what], "maxTimeMS": 1000})
            got.append((reply, time.monotonic() - start))

        thread = threading.Thread(target=write)
        with _Held(client):
            thread.start()
            time.sleep(2.5)
        thread.join()
        db = client.pressure
        reply, took = got[0]
        return {
            "waited": took > 1.5,
            "reply": reply,
            "updated": db.u.count_documents({"m": 1}),
            "w": db.w.count_documents({}),
            "collections": sorted(db.list_collection_names()),
        }

    both = {name: outcome(client) for name, client in servers.items()}
    assert both["mongod"]["waited"], both["mongod"]
    if what == "update of many":
        # mongod commits each document, this server up to 10 ms of them: both
        # stop at the first yield after the wait, short of the end only when
        # that much was left.
        assert both["mongod"].pop("updated") == 1
        assert both["rust"].pop("updated") >= 1
    same(both["rust"], both["mongod"])
