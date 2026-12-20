"""`$densify` over dates, and a `$setWindowFields` range window in calendar
units. mongod steps a date densify by adding `step` units to the PREVIOUS
value, as `$dateAdd` does, so a month step from 31 October gives 30 November,
30 December, 30 January, 28 February. Before 2026-12-20 this server refused
every `$densify` with a `unit`, and every range window whose unit is `month`,
`quarter` or `year`, with code 2 (measured 8.2.11, 2026-12-20)."""

from __future__ import annotations

import datetime
from typing import Any

import pytest
from bson import Decimal128, Int64

from tests.mongod_live.conftest import mongo_answer, same

D = datetime.datetime

DATES = [
    {"_id": 1, "t": D(2026, 1, 1), "g": "a"},
    {"_id": 2, "t": D(2026, 1, 4), "g": "a"},
    {"_id": 3, "t": D(2026, 3, 31), "g": "b"},
]
NUMBERS = [{"_id": 1, "v": 1}, {"_id": 2, "v": 4}]
STRINGS = [{"_id": 1, "t": "x"}, {"_id": 2, "t": D(2026, 1, 4)}]
MIXED = [{"_id": 1, "t": D(2026, 1, 1)}, {"_id": 2, "t": 5}, {"_id": 3, "t": D(2026, 1, 3)}]
WINDOW = [
    {"_id": i, "t": t}
    for i, t in enumerate(
        [
            D(2025, 11, 30),
            D(2025, 12, 31),
            D(2026, 1, 31),
            D(2026, 2, 28),
            D(2026, 3, 31),
            D(2027, 2, 28),
        ]
    )
]


def _seed(client: Any) -> Any:
    db = client["densify_dates"]
    for name, docs in [
        ("d", DATES),
        ("n", NUMBERS),
        ("s", STRINGS),
        ("m", MIXED),
        ("w", WINDOW),
    ]:
        db[name].drop()
        db[name].insert_many(docs)
    return db


def _densify(field: str = "t", partition: list[str] | None = None, **range_: Any) -> dict[str, Any]:
    spec: dict[str, Any] = {"field": field, "range": range_}
    if partition is not None:
        spec["partitionByFields"] = partition
    return {"$densify": spec}


# (name, collection, pipeline). One partition each, or none: mongod finishes
# several partitions in its hash table's order, which varies between runs.
ORDERED: list[tuple[str, str, list[dict[str, Any]]]] = [
    ("day full", "d", [_densify(step=1, unit="day", bounds="full"), {"$limit": 12}]),
    ("hour", "d", [_densify(step=12, unit="hour", bounds="full"), {"$limit": 9}]),
    (
        "millisecond",
        "d",
        [_densify(step=43200000, unit="millisecond", bounds="full"), {"$limit": 9}],
    ),
    ("week full", "d", [_densify(step=1, unit="week", bounds="full")]),
    ("month full", "d", [_densify(step=1, unit="month", bounds="full")]),
    ("quarter full", "d", [_densify(step=1, unit="quarter", bounds="full")]),
    ("year full", "d", [_densify(step=1, unit="year", bounds="full")]),
    ("partition bounds", "d", [_densify(step=20, unit="day", bounds="partition", partition=["g"])]),
    (
        "month in a partition",
        "d",
        [_densify(step=1, unit="month", bounds="partition", partition=["g"])],
    ),
    (
        "days over bounds",
        "d",
        [_densify(step=1, unit="day", bounds=[D(2025, 12, 30), D(2026, 1, 6)])],
    ),
    ("month end", "d", [_densify(step=1, unit="month", bounds=[D(2025, 10, 31), D(2026, 4, 1)])]),
    ("quarter", "d", [_densify(step=1, unit="quarter", bounds=[D(2025, 11, 30), D(2026, 12, 1)])]),
    ("leap year", "d", [_densify(step=1, unit="year", bounds=[D(2024, 2, 29), D(2028, 3, 1)])]),
    (
        "second",
        "d",
        [_densify(step=30, unit="second", bounds=[D(2026, 1, 1), D(2026, 1, 1, 0, 2)])],
    ),
    ("minute", "d", [_densify(step=1, unit="minute", bounds=[D(2026, 1, 1), D(2026, 1, 1, 0, 3)])]),
    ("equal bounds", "d", [_densify(step=1, unit="day", bounds=[D(2026, 1, 5), D(2026, 1, 5)])]),
    (
        "no documents",
        "empty",
        [_densify(step=1, unit="day", bounds=[D(2026, 1, 1), D(2026, 1, 3)])],
    ),
    ("double step", "d", [_densify(step=1.0, unit="day", bounds="full"), {"$limit": 6}]),
    ("long step", "d", [_densify(step=Int64(2), unit="day", bounds="full"), {"$limit": 6}]),
    (
        "decimal step",
        "d",
        [_densify(step=Decimal128("1"), unit="day", bounds="full"), {"$limit": 6}],
    ),
    ("null unit", "n", [_densify("v", step=1, unit=None, bounds="full")]),
    # Refused, by name.
    ("date value, no unit", "d", [_densify(step=1, bounds="full")]),
    ("numeric value, a unit", "n", [_densify("v", step=1, unit="day", bounds="full")]),
    (
        "numeric value, date bounds",
        "n",
        [_densify("v", step=1, unit="day", bounds=[D(2026, 1, 1), D(2026, 1, 3)])],
    ),
    ("date value, numeric bounds", "d", [_densify(step=1, bounds=[1, 3])]),
    ("mixed values", "m", [_densify(step=1, unit="day", bounds="full")]),
    ("a string value", "s", [_densify(step=1, unit="day", bounds="full")]),
    ("unknown unit", "d", [_densify(step=1, unit="fortnight", bounds="full")]),
    ("unit of the wrong type", "d", [_densify(step=1, unit=5, bounds="full")]),
    ("fractional step", "d", [_densify(step=1.5, unit="day", bounds="full")]),
    ("zero step", "d", [_densify(step=0, unit="day", bounds="full")]),
    ("numeric bounds, a unit", "d", [_densify(step=1, unit="day", bounds=[1, 5])]),
    ("date bounds, no unit", "d", [_densify(step=1, bounds=[D(2026, 1, 1), D(2026, 1, 5)])]),
    ("bounds of two kinds", "d", [_densify(step=1, unit="day", bounds=[D(2026, 1, 1), 5])]),
    (
        "descending bounds",
        "d",
        [_densify(step=1, unit="day", bounds=[D(2026, 1, 5), D(2026, 1, 1)])],
    ),
]


@pytest.mark.parametrize("case", ORDERED, ids=[c[0] for c in ORDERED])
def test_a_date_densify_answers_as_mongod_does(
    rust_mongo: Any, mongod: Any, case: tuple[str, str, list[dict[str, Any]]]
) -> None:
    _, coll, pipeline = case
    ours, theirs = _seed(rust_mongo), _seed(mongod)
    same(
        mongo_answer(lambda: list(ours[coll].aggregate(pipeline))),
        mongo_answer(lambda: list(theirs[coll].aggregate(pipeline))),
    )


# Several partitions filled on to a shared end: the documents are mongod's,
# in whatever order its partitions finish.
PARTITIONED: list[tuple[str, dict[str, Any]]] = [
    ("month, full", _densify(step=1, unit="month", bounds="full", partition=["g"])),
    (
        "week, bounds",
        _densify(step=1, unit="week", bounds=[D(2026, 1, 1), D(2026, 1, 20)], partition=["g"]),
    ),
    (
        "month end, bounds",
        _densify(step=1, unit="month", bounds=[D(2026, 1, 31), D(2026, 5, 1)], partition=["g"]),
    ),
]


@pytest.mark.parametrize("case", PARTITIONED, ids=[c[0] for c in PARTITIONED])
def test_a_partitioned_date_densify_makes_mongods_documents(
    rust_mongo: Any, mongod: Any, case: tuple[str, dict[str, Any]]
) -> None:
    _, stage = case

    def answer(db: Any) -> list[tuple[str, str, str]]:
        docs = list(db["d"].aggregate([stage]))
        return sorted((d.get("g", ""), d["t"].isoformat(), str(d.get("_id"))) for d in docs)

    same(answer(_seed(rust_mongo)), answer(_seed(mongod)))


WINDOWS: list[tuple[str, dict[str, Any], int]] = [
    ("the month before", {"range": [-1, 0], "unit": "month"}, 1),
    ("the month after", {"range": [0, 1], "unit": "month"}, 1),
    ("a quarter each side", {"range": [-1, 1], "unit": "quarter"}, 1),
    ("unbounded to a year on", {"range": ["unbounded", 1], "unit": "year"}, 1),
    ("current to two months on", {"range": ["current", 2], "unit": "month"}, 1),
    ("two months back to one", {"range": [-2, -1], "unit": "month"}, 1),
    ("days", {"range": [-31, 0], "unit": "day"}, 1),
    ("a fractional bound", {"range": [-1.5, 0], "unit": "month"}, 1),
    ("an unknown unit", {"range": [-1, 0], "unit": "fortnight"}, 1),
    ("a descending sort", {"range": [-1, 0], "unit": "month"}, -1),
]


@pytest.mark.parametrize("case", WINDOWS, ids=[c[0] for c in WINDOWS])
def test_a_range_window_in_calendar_units_answers_as_mongod_does(
    rust_mongo: Any, mongod: Any, case: tuple[str, dict[str, Any], int]
) -> None:
    _, window, direction = case
    pipeline = [
        {
            "$setWindowFields": {
                "sortBy": {"t": direction},
                "output": {
                    "n": {"$sum": 1, "window": window},
                    "ids": {"$push": "$_id", "window": window},
                },
            }
        },
        {"$sort": {"_id": 1}},
    ]
    ours, theirs = _seed(rust_mongo), _seed(mongod)
    same(
        mongo_answer(lambda: list(ours["w"].aggregate(pipeline))),
        mongo_answer(lambda: list(theirs["w"].aggregate(pipeline))),
    )
