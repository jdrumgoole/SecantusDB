"""Found while working RM-363 (2026-11-30)."""

from __future__ import annotations

import datetime
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer


@pytest.mark.backlog("RM-918")
@pytest.mark.parametrize("direction", [-1, 2])
def test_a_natural_hint_on_a_time_series_collection_gives_its_direction(
    rust_mongo: Any, mongod: Any, direction: int
) -> None:
    """mongod 8.2.11 reads the buckets backward under `{$natural: -1}`, and
    refuses a direction other than 1 and -1 (measured 2026-11-30). This
    server reads them forward for both."""

    def read(client: Any) -> Any:
        db = client["rm363_natural"]
        client.drop_database(db.name)
        db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
        base = datetime.datetime(2024, 1, 1)
        db.ts.insert_many(
            [{"t": base + datetime.timedelta(seconds=i), "m": i % 5, "v": i} for i in range(30)]
        )
        command = {"find": "ts", "filter": {}, "hint": {"$natural": direction}}
        answer = mongo_answer(lambda: [d["v"] for d in db.command(command)["cursor"]["firstBatch"]])
        client.drop_database(db.name)
        return answer

    assert read(rust_mongo) == read(mongod)
