"""`serverStatus.opcounters` moves as mongod's does.

An insert is counted by its documents and an update or a delete by its
statements, however the driver sent them. pymongo sends a batch as an
`OP_MSG` document sequence, apart from the command's body, and counted from
the body alone an `insert_many` of five moved `opcounters.insert` by 1 here
and by 5 on mongod 8.2.11 (2026-12-20, found by the admin console's
dashboard, whose insert rate is this counter).
"""

from __future__ import annotations

from typing import Any

import pymongo
import pymongo.errors
import pytest
from bson.son import SON

from tests.mongod_live.conftest import same

_WRITES = ("insert", "update", "delete")
_JOBS = ("sessionsCollectionJobCount", "transactionReaperJobCount")


def _moved(client: Any, act: Any) -> dict[str, int]:
    """What `act` moved the counters by, once two measurements in a row agree.

    The logical session cache's jobs run every five minutes and their writes
    are counted too, so a measurement one of them began in is taken again. One
    already under way when the measurement began moves no job count: mongod
    8.2.11 once counted an update and two deletes beside an `insert_one`
    (2026-12-31). Every case counts the same each time it runs."""
    last = None
    while True:
        before = client.admin.command("serverStatus")
        act(client["opcounters"]["c"])
        after = client.admin.command("serverStatus")
        cache = [s["logicalSessionRecordCache"] for s in (before, after)]
        if any(cache[0][job] != cache[1][job] for job in _JOBS):
            continue
        moved = {n: after["opcounters"][n] - before["opcounters"][n] for n in _WRITES}
        if moved == last:
            return moved
        last = moved


_CASES = {
    "insert_one": lambda c: c.insert_one({"k": 0}),
    "insert_many_of_5": lambda c: c.insert_many([{"k": i} for i in range(5)]),
    "insert_many_of_1": lambda c: c.insert_many([{"k": 9}]),
    # The documents inline in the body, as a hand-written command has them.
    "insert_command_of_3": lambda c: c.database.command(
        SON([("insert", c.name), ("documents", [{"k": i} for i in range(3)])])
    ),
    # Unordered, with a duplicate key in the middle: what is counted is what
    # was asked for, not what was stored.
    "insert_many_with_a_duplicate": lambda c: _refused(
        lambda: c.insert_many([{"_id": "d"}, {"_id": "d"}, {"_id": "e"}], ordered=False)
    ),
    "update_many": lambda c: c.update_many({}, {"$set": {"u": 1}}),
    "bulk_of_two_updates": lambda c: c.bulk_write(
        [_update({"k": 0}), _update({"k": 1})], ordered=True
    ),
    "delete_many": lambda c: c.delete_many({"k": {"$gte": 3}}),
    "mixed_bulk": lambda c: c.bulk_write(
        [_insert({"k": 20}), _insert({"k": 21}), _update({"k": 20}), _delete({"k": 21})]
    ),
}


def _refused(act: Any) -> None:
    """The write is refused in part, and says so: on both servers."""
    with pytest.raises(pymongo.errors.BulkWriteError):
        act()


def _insert(doc: dict) -> Any:
    return pymongo.InsertOne(doc)


def _update(match: dict) -> Any:
    return pymongo.UpdateOne(match, {"$inc": {"n": 1}})


def _delete(match: dict) -> Any:
    return pymongo.DeleteOne(match)


@pytest.mark.parametrize("case", list(_CASES))
def test_a_write_moves_opcounters_as_on_mongod(rust_mongo: Any, mongod: Any, case: str) -> None:
    act = _CASES[case]
    theirs = _moved(mongod, act)
    assert any(theirs.values()), theirs
    same(_moved(rust_mongo, act), theirs)
