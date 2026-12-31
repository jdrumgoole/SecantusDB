"""A multi-document update that fails part-way, yielding as it writes.

mongod 8.2.11 updates each document as its scan reaches it, so a filter that
fails on one document leaves every match before it updated, however often the
update yielded. This server reads ahead of what it writes: its read has met
the failure while matches from before it are still to be written, and a yield
between two of those ended the update there (78 updated of 160, on a slow CI
runner, 2026-12-31; found by RM-936's test).
"""

from __future__ import annotations

from typing import Any

import pymongo.errors
import pytest

from tests.mongod_live.conftest import same

_PERIOD = "internalQueryExecYieldPeriodMS"
_DOCS = 3000


def _failing_update(client: Any, indexed: bool) -> tuple:
    client.drop_database("fails_yielding")
    coll = client.fails_yielding.c
    coll.insert_many([{"_id": i, "a": 1, "d": 0 if i == _DOCS - 5 else 1} for i in range(_DOCS)])
    if indexed:
        coll.create_index("a")
    query = {"a": 1, "$expr": {"$gt": [{"$divide": [1, "$d"]}, 0]}}
    with pytest.raises(pymongo.errors.WriteError) as refused:
        coll.update_many(query, {"$set": {"hit": 1}})
    hit = [d["_id"] for d in coll.find({"hit": 1}, {"_id": 1}).sort("_id", 1)]
    return refused.value.code, len(hit), hit[-1:]


@pytest.mark.parametrize("indexed", [False, True], ids=["collection scan", "index scan"])
def test_every_match_before_the_failure_is_updated(
    rust_mongo: Any, mongod: Any, indexed: bool
) -> None:
    answers = []
    for client in (rust_mongo, mongod):
        was = client.admin.command("setParameter", 1, **{_PERIOD: 1})["was"]
        try:
            answers.append(_failing_update(client, indexed))
        finally:
            client.admin.command("setParameter", 1, **{_PERIOD: was})
    ours, theirs = answers
    assert theirs[1] == _DOCS - 5, theirs
    same(ours, theirs)
