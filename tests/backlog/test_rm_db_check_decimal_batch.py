"""RM-892: the bounds of `dbCheck`'s `extraIndexKeysCheck` hash read over
decimal keys between 2**53 and 2**55 with a fraction, against mongod 8.2.11."""

from __future__ import annotations

import time
from typing import Any

import pytest
from bson import Decimal128, MaxKey, MinKey

from tests.mongod_live.conftest import mongod_rs, rust_mongo  # noqa: F401
from tests.mongod_live.test_db_check_extra_index_keys import _DECIMALS

pytestmark = pytest.mark.timeout(120)

# Each of 2**53's fractions, then the same of the integers after it: the
# second integer's keys decode as the first's.
_FRACTIONS = [f"{2**53 + i}.{f}" for i in range(5) for f in ("25", "5", "75")]


def _batches(client: Any, values: list[str], keys: list, options: dict) -> list:
    db = client["rm892"]
    client.drop_database("rm892")
    before = client.local["oplog.rs"].find().sort("$natural", -1).limit(1)[0]["ts"]
    db.c.insert_many([{"_id": i, "x": Decimal128(v), "y": i % 2} for i, v in enumerate(values)])
    index = db.c.create_index(keys)
    db.command(
        {
            "dbCheck": "c",
            "validateMode": "extraIndexKeysCheck",
            "secondaryIndex": index,
            **options,
        }
    )
    query = {"ts": {"$gt": before}, "o.dbCheck": "rm892.c"}
    deadline = time.monotonic() + 10
    while True:
        entries = [e["o"] for e in client.local["oplog.rs"].find(query)]
        if any(o.get("type") == "stop" for o in entries):
            break
        assert time.monotonic() < deadline, "the dbCheck run did not stop"
        time.sleep(0.05)
    client.drop_database("rm892")
    return [(o["md5"], o["batchStart"], o["batchEnd"]) for o in entries if o.get("type") == "batch"]


@pytest.mark.backlog_fixed("RM-892")
def test_a_fraction_past_two_to_the_53_hashes_as_mongod(
    rust_mongo: Any,  # noqa: F811
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 bounds the batch by its key's lossy decoding
    (`9007199254740992.5`) and hashes no key in it; this server hashed the
    document's key."""
    args = ([*_DECIMALS, "9007199254740993.5"], [("x", 1)], {"maxDocsPerBatch": 1})
    assert _batches(rust_mongo, *args) == _batches(mongod_rs, *args)


@pytest.mark.backlog_fixed("RM-892")
@pytest.mark.parametrize("docs_per_batch", [1, 2, 3])
@pytest.mark.parametrize("sign", ["", "-"])
@pytest.mark.parametrize(
    ("keys", "bounds"),
    [
        ([("x", 1)], {}),
        ([("x", 1), ("y", -1)], {}),
        ([("x", -1)], {"start": {"x": MaxKey()}, "end": {"x": MinKey()}}),
    ],
    ids=["ascending", "compound", "descending"],
)
def test_a_batch_hashes_the_keys_between_its_decoded_bounds(
    rust_mongo: Any,  # noqa: F811
    mongod_rs: Any,  # noqa: F811
    keys: list,
    bounds: dict,
    sign: str,
    docs_per_batch: int,
) -> None:
    """Where a bound decodes as another key, mongod 8.2.11 hashes that key,
    or more or fewer keys than the batch looked up; this server hashed
    those it looked up."""
    options = {"maxDocsPerBatch": docs_per_batch, **bounds}
    args = ([sign + v for v in _FRACTIONS], keys, options)
    expected = _batches(mongod_rs, *args)
    assert len(expected) == len(_FRACTIONS) // docs_per_batch + bool(
        len(_FRACTIONS) % docs_per_batch
    )
    assert _batches(rust_mongo, *args) == expected
