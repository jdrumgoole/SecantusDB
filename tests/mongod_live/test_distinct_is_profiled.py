"""What a ``distinct`` examined, as its profile entry and slow-query line
count it, compared with mongod (measured 8.2.11, 2027-01-01)."""

from __future__ import annotations

import datetime
import json
from typing import Any

import pytest

from tests.mongod_live.conftest import same

START = datetime.datetime(2026, 1, 1)


@pytest.mark.parametrize("query", [{}, {"m": 1}, {"x": {"$gt": 20}}])
@pytest.mark.parametrize("key", ["m", "x"])
def test_a_time_series_distinct_counts_its_buckets(
    rust_mongo: Any, mongod: Any, key: str, query: dict[str, Any]
) -> None:
    def ran(client: Any) -> Any:
        client.drop_database("distinct_ts")
        db = client["distinct_ts"]
        db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
        db.ts.insert_many(
            [
                {"t": START + datetime.timedelta(minutes=i * 30), "m": i % 3, "x": i}
                for i in range(30)
            ]
        )
        db.command("profile", 2)
        # mongod answers in no order of its own.
        values = db.ts.distinct(key, query)
        entry = db["system.profile"].find_one({"command.distinct": "ts"})
        return sorted(values), entry["keysExamined"], entry["docsExamined"]

    same(ran(rust_mongo), ran(mongod))


def test_a_distinct_of_a_missing_collection_checks_for_an_interrupt_as_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    def ran(client: Any) -> Any:
        client.drop_database("distinct_none")
        db = client["distinct_none"]
        db.command("profile", 0, slowms=-1)
        try:
            db.command({"distinct": "missing", "key": "a"})
        finally:
            db.command("profile", 0, slowms=100)
        lines = [json.loads(line) for line in client.admin.command("getLog", "global")["log"]]
        slow = [
            line["attr"]
            for line in lines
            if line.get("msg") == "Slow query" and line["attr"]["ns"] == "distinct_none.missing"
        ]
        return slow[-1].get("numInterruptChecks")

    same(ran(rust_mongo), ran(mongod))
