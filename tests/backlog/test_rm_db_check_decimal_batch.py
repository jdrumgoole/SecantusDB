"""RM-892: `dbCheck`'s `extraIndexKeysCheck` over a decimal key between
2**53 and 2**55 with a fraction, against mongod 8.2.11."""

from __future__ import annotations

import time
from typing import Any

import pytest
from bson import Decimal128

from tests.mongod_live.conftest import mongod_rs, rust_mongo  # noqa: F401
from tests.mongod_live.test_db_check_extra_index_keys import _DECIMALS

pytestmark = pytest.mark.timeout(120)


def _batches(client: Any) -> list:
    db = client["rm892"]
    client.drop_database("rm892")
    values = [*_DECIMALS, "9007199254740993.5"]
    db.c.insert_many([{"_id": i, "x": Decimal128(v)} for i, v in enumerate(values)])
    db.c.create_index("x")
    db.command(
        {
            "dbCheck": "c",
            "validateMode": "extraIndexKeysCheck",
            "secondaryIndex": "x_1",
            "maxDocsPerBatch": 1,
        }
    )
    deadline = time.monotonic() + 10
    while True:
        entries = [e["o"] for e in client.local["oplog.rs"].find({"o.dbCheck": "rm892.c"})]
        if any(o.get("type") == "stop" for o in entries) or time.monotonic() > deadline:
            break
        time.sleep(0.05)
    client.drop_database("rm892")
    return [(o["md5"], o["batchStart"], o["batchEnd"]) for o in entries if o.get("type") == "batch"]


@pytest.mark.backlog("RM-892")
def test_a_fraction_past_two_to_the_53_hashes_as_mongod(
    rust_mongo: Any,  # noqa: F811
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 bounds the batch by its key's lossy decoding
    (`9007199254740992.5`) and hashes no key in it; this server hashes the
    document's key."""
    assert _batches(rust_mongo) == _batches(mongod_rs)
