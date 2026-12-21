"""`$sample`'s `size` is refused unless it is a positive number.

mongod refuses a `size` of zero as it does a negative one (28747, "size
argument to $sample must be a positive integer"); this server answered an
empty batch for zero. Measured mongod 8.2.11, 2026-12-21; found by the admin
console's schema page.
"""

from __future__ import annotations

from typing import Any

import pytest
from bson.decimal128 import Decimal128
from bson.int64 import Int64

from tests.mongod_live.conftest import mongo_answer, same

SIZES: list[Any] = [
    0,
    0.0,
    -0.0,
    Int64(0),
    Decimal128("0"),
    0.5,
    0.99,
    1.5,
    -0.5,
    -1,
    1,
    Int64(3),
    Decimal128("2"),
    Decimal128("0.5"),
    float("nan"),
    float("inf"),
    "3",
    None,
    True,
]


def _measured(client: Any, size: Any) -> Any:
    coll = client["sample_size"]["t"]
    coll.drop()
    coll.insert_many([{"_id": i} for i in range(10)])

    def run() -> int:
        reply = client["sample_size"].command(
            {"aggregate": "t", "pipeline": [{"$sample": {"size": size}}], "cursor": {}}
        )
        return len(reply["cursor"]["firstBatch"])

    return mongo_answer(run)


@pytest.mark.parametrize("size", SIZES, ids=[repr(s) for s in SIZES])
def test_a_sample_size_is_refused_or_kept_as_on_mongod(
    rust_mongo: Any, mongod: Any, size: Any
) -> None:
    same(_measured(rust_mongo, size), _measured(mongod, size))
