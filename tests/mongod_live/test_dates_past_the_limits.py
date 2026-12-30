"""Dates built from numbers near the int64 limits, against mongod 8.2.

Adding two of them panicked a debug build, and only it (#1784).
"""

from __future__ import annotations

from typing import Any

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same

_NUMBERS = ["9223372036854775807", "-9223372036854775807", "4611686018427387904", "2147483648"]
_SHAPES = [
    "@N", "N seconds @N", "1 second @N", "N sat @N", "N seconds @N N seconds", "N days @1",
    "@N +1 second", "2020-01-01 N days", "2020-01-01 N months", "2020-01-01 N weekdays",
    "2020-01-01 N monday",
]  # fmt: skip


def test_a_date_past_the_limits_is_answered_as_mongod_does(rust_mongo: Any, mongod: Any) -> None:
    texts = [shape.replace("N", number) for shape in _SHAPES for number in _NUMBERS]

    def run(client: Any) -> dict:
        db = client.limits
        out = {}
        for text in texts:
            stages = [
                {"$documents": [{"s": text}]},
                {"$project": {"d": {"$toLong": {"$dateFromString": {"dateString": "$s"}}}}},
            ]
            out[text] = mongo_answer(lambda p=stages: list(db.aggregate(p)))[:3]
        return out

    same(run(rust_mongo), run(mongod))
