"""A string too small for a normal double, converted on Windows (RM-10040,
found 2026-12-15 working RM-10036).

mongod parses a string as a double with `strtod` and refuses an ERANGE as
241 "Out of range". glibc's `strtod` reports a subnormal result as ERANGE;
Microsoft's C runtime reports only an underflow to zero. So mongod 8.2.11
for Windows (Windows 11 build 26300) converts `"4.9e-324"` to `5e-324` and
`"2.2250738585072011e-308"` to its subnormal, and refuses `"1e-400"`, where
Linux mongod refuses all three (`test_rm_found_2026_10_21b.py::test_convert`).
The Windows build of this server refused all three.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer, only_on

STRINGS = ["4.9e-324", "-4.9e-324", "2.2250738585072011e-308", "1e-400", "-1e-400"]


def _answers(client: Any) -> list:
    db = client.rmstrtod
    db.drop_collection("c")
    db.c.insert_one({"_id": 1})
    return [
        mongo_answer(
            lambda s=s: list(
                db.c.aggregate(
                    [{"$project": {"_id": 0, "z": {"$convert": {"input": s, "to": "double"}}}}]
                )
            )
        )
        for s in STRINGS
    ]


@pytest.mark.backlog_fixed("RM-10040")
def test_a_subnormal_string_converts_as_mongod_for_windows_converts_it(
    rust_mongo: Any, mongod: Any
) -> None:
    """Each string's `$convert` to double: the value, or the error and its
    message, as mongod for Windows answers."""
    only_on("win32", why="Microsoft's strtod reports no ERANGE for a subnormal")
    assert _answers(rust_mongo) == _answers(mongod)
