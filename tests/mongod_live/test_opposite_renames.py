"""Renames of two collections onto each other, at once, against mongod 8.2.

Each took the lock of the name it renamed and waited for the other's, so both
clients, and every later use of either collection, waited for ever (#2075).
mongod orders the two locks within one database. Between two databases its own
renames wait for each other (no answer in 20 s on 8.2.12, 2026-12-29), so there
only this server is asked, and has to finish.
"""

from __future__ import annotations

import threading
import time
from typing import Any

import pymongo

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same


def _rename_both_ways(client: Any, names: tuple[str, str]) -> list[Any]:
    host, port = client.address
    answers: list[Any] = []

    def rename(source: str, to: str) -> None:
        command = {"renameCollection": source, "to": to, "dropTarget": True}
        with pymongo.MongoClient(host, port, directConnection=True, socketTimeoutMS=20_000) as own:
            try:
                answers.append(mongo_answer(lambda: own.admin.command(command)["ok"]))
            except pymongo.errors.PyMongoError as e:
                answers.append(type(e).__name__)

    def waiting() -> int:
        ops = client.admin.command("currentOp")["inprog"]
        return sum("renameCollection" in op.get("command", {}) for op in ops)

    for name in names:
        client.get_database(name.split(".")[0])[name.split(".")[1]].insert_one({})
    threads = [
        threading.Thread(target=rename, args=pair, daemon=True) for pair in (names, names[::-1])
    ]
    # The transaction holds both collections, so that both renames are
    # waiting when it lets them go.
    with client.start_session() as session:
        session.start_transaction()
        for name in names:
            db, coll = name.split(".")
            client[db][coll].find_one({}, session=session)
        for t in threads:
            t.start()
        deadline = time.monotonic() + 15
        while waiting() < 2:
            assert time.monotonic() < deadline, "the renames did not wait"
            time.sleep(0.05)
        session.abort_transaction()
    for t in threads:
        t.join(60)
    return answers


def test_opposite_renames_finish(rust_mongo: Any, mongod_rs: Any) -> None:
    names = ("renames.x", "renames.y")
    same(_rename_both_ways(rust_mongo, names), _rename_both_ways(mongod_rs, names))


def test_opposite_renames_between_databases_finish(rust_mongo: Any) -> None:
    answers = _rename_both_ways(rust_mongo, ("renames.x", "renames_other.y"))
    assert answers == [("ok", 1.0)] * 2
