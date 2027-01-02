"""What `$setWindowFields` refuses of its arguments, and in which order, and
what it makes of the sorts, partitions and output paths it takes, compared
with mongod (8.2.11, 2027-01-02)."""

from __future__ import annotations

from typing import Any

import pytest
from bson import Int64

from tests.mongod_live.conftest import mongo_answer, same

_DB = "window_arguments"
_BY = {"v": 1}
_SUM = {"$sum": "$v"}
_BACK = {"documents": [-1, 0]}


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod_rs):
        client.drop_database(_DB)
        db = client[_DB]
        db.c.insert_many(
            [
                {
                    "_id": i,
                    "v": (i * 3) % 7,
                    "a": i % 2,
                    "z": None if i % 2 else i,
                    "arr": [{"q": None}, {"p": i}, 5, [{"p": 1}]],
                    "o": {"a": 1},
                }
                for i in range(5)
            ]
        )
        db.create_collection("empty")
    return rust_mongo[_DB], mongod_rs[_DB]


def _answers(seeded: tuple[Any, Any], coll: str, pipeline: list[Any]) -> None:
    ours, theirs = (mongo_answer(lambda db=db: list(db[coll].aggregate(pipeline))) for db in seeded)
    same(ours, theirs)


_SORTS: dict[str, dict[str, Any]] = {
    "none": {},
    "empty": {"sortBy": {}},
    "null": {"sortBy": None},
    "double": {"sortBy": {"v": 1.0}},
    "down": {"sortBy": {"v": -1.0}},
    "fraction": {"sortBy": {"v": 1.5}},
    "long": {"sortBy": {"v": Int64(-1)}},
    "two": {"sortBy": {"v": 2}},
    "string": {"sortBy": {"v": "a"}},
}
_FUNCTIONS: dict[str, Any] = {
    "sum": _SUM,
    "sum of two": {**_SUM, "window": _BACK},
    "sum of a range": {**_SUM, "window": {"range": [-1, 0]}},
    "shift": {"$shift": {"output": "$v", "by": 1}},
    "average": {"$expMovingAvg": {"input": "$v", "N": 2}},
    "derivative": {"$derivative": {"input": "$v"}, "window": _BACK},
    "rank": {"$rank": {}},
    "number": {"$documentNumber": {}},
    "locf": {"$locf": "$z"},
    "linear": {"$linearFill": "$z"},
    "push": {"$push": "$v"},
}


@pytest.mark.parametrize("coll", ["c", "empty"])
@pytest.mark.parametrize("sort", _SORTS)
@pytest.mark.parametrize("function", _FUNCTIONS)
def test_a_function_and_its_sort(
    seeded: tuple[Any, Any], function: str, sort: str, coll: str
) -> None:
    spec = {**_SORTS[sort], "output": {"r": _FUNCTIONS[function]}}
    _answers(seeded, coll, [{"$setWindowFields": spec}])


_ARGUMENTS: dict[str, Any] = {
    "shift, unknown and bad by": {"$shift": {"q": 1, "by": "a", "output": "$v"}},
    "shift, bad by and unknown": {"$shift": {"by": "a", "q": 1, "output": "$v"}},
    "shift of nothing": {"$shift": {}},
    "shift, a field for a default": {"$shift": {"default": "$a", "by": 1, "output": "$v"}},
    "shift, no document, a window": {"$shift": 1, "window": _BACK},
    "shift, a window": {"$shift": {"output": "$v", "by": 1}, "window": _BACK},
    "shift, a made default": {"$shift": {"default": {"$add": [1, 2]}, "by": 9, "output": "$v"}},
    "rank of null": {"$rank": None},
    "rank of a number, a window": {"$rank": 1, "window": _BACK},
    "derivative, unknown": {"$derivative": {"input": "$v", "q": 1}},
    "derivative of nothing": {"$derivative": {}},
    "derivative, no such unit": {"$derivative": {"input": "$v", "unit": "x"}, "window": _BACK},
    "average of nothing": {"$expMovingAvg": {}},
    "average, both": {"$expMovingAvg": {"input": "$v", "N": 2, "alpha": 0.5}},
    "average of zero": {"$expMovingAvg": {"input": "$v", "N": 0}},
    "average of a fraction": {"$expMovingAvg": {"input": "$v", "N": 1.5}},
    "average, alpha of one": {"$expMovingAvg": {"input": "$v", "alpha": 1}},
    "locf, a window": {"$locf": "$z", "window": _BACK},
    "linear, a window": {"$linearFill": "$z", "window": _BACK},
    "no such function": {"$foo": 1},
}


@pytest.mark.parametrize("by", [{}, {"sortBy": _BY}], ids=["unsorted", "sorted"])
@pytest.mark.parametrize("name", _ARGUMENTS)
def test_a_functions_arguments(seeded: tuple[Any, Any], name: str, by: dict[str, Any]) -> None:
    _answers(seeded, "c", [{"$setWindowFields": {**by, "output": {"r": _ARGUMENTS[name]}}}])


_MANY = {f"k{i}": 1 for i in range(32)}
_SPECS: dict[str, dict[str, Any]] = {
    "by an array": {"partitionBy": [1]},
    "by a literal array": {"partitionBy": {"$literal": [1]}},
    "by a made array": {"partitionBy": {"$concatArrays": [[1], [2]]}},
    "by an array, and a bad sort": {"partitionBy": [1], "sortBy": {"v": 2}},
    "by an array field": {"partitionBy": "$arr"},
    "by an error": {"partitionBy": {"$divide": [1, 0]}},
    "by $$": {"partitionBy": "$$"},
    "by $": {"partitionBy": "$"},
    "by $$NOW": {"partitionBy": "$$NOW"},
    "by a document": {"partitionBy": {"p": "$a"}, "sortBy": _BY},
    "32 fields": {"sortBy": _MANY},
    "32 fields and a partition": {"sortBy": _MANY, "partitionBy": "$a"},
    "33 fields": {"sortBy": {**_MANY, "q": 1}},
    "a part of another": {"output": {"r": _SUM, "r.a": _SUM}},
    "another's part": {"output": {"r.a": _SUM, "r": _SUM}},
    "two in one": {"output": {"r.a": _SUM, "r.b": _SUM}},
    "under an array": {"output": {"arr.q": _SUM}},
    "deep under an array": {"output": {"arr.q.r": _SUM}},
    "under a number": {"output": {"v.q": _SUM}},
    "under a document": {"output": {"o.q": _SUM}},
}


@pytest.mark.parametrize("coll", ["c", "empty"])
@pytest.mark.parametrize("name", _SPECS)
def test_partitions_sorts_and_paths(seeded: tuple[Any, Any], name: str, coll: str) -> None:
    spec = {"output": {"r": _SUM}, **_SPECS[name]}
    _answers(seeded, coll, [{"$setWindowFields": spec}])


@pytest.mark.parametrize(
    "stage",
    [
        {"$addFields": {"x": "$$"}},
        {"$addFields": {"x": {"$add": ["$$", 1]}}},
        {"$project": {"x": "$$"}},
        {"$group": {"_id": "$$"}},
    ],
    ids=str,
)
def test_a_variable_with_no_name(seeded: tuple[Any, Any], stage: dict[str, Any]) -> None:
    _answers(seeded, "c", [stage])


_SHIFT: dict[str, Any] = {"output": "$v", "by": 1}


@pytest.mark.parametrize("window", [{}, 1, {"documents": [-1, 1]}], ids=str)
@pytest.mark.parametrize("arg", [_SHIFT, {}, 1, {"output": "$v"}, {**_SHIFT, "q": 1}], ids=str)
def test_shift_reads_its_fields_in_order(seeded: tuple[Any, Any], arg: Any, window: Any) -> None:
    for spec in (
        {"$shift": arg, "window": window},
        {"window": window, "$shift": arg},
        {"$shift": arg, "window": window, "z": 1},
        {"$shift": arg, "z": 1, "window": window},
        {"$shift": arg, "window": window, "$sum": 1},
    ):
        stage = {"$setWindowFields": {"sortBy": {"_id": 1}, "output": {"r": spec}}}
        _answers(seeded, "c", [stage])


def test_a_window_of_documents_that_hold_a_nan(seeded: tuple[Any, Any]) -> None:
    """A NaN does not equal itself: stages that hold one are still the same."""
    docs = [{"_id": i, "x": i % 2, "v": v} for i, v in enumerate((1, float("nan"), 2, 3))]
    window = {"$setWindowFields": {"sortBy": {"x": 1}, "output": {"r": {"$max": "$v"}}}}
    for behind in ({"$sort": {"_id": 1}}, {"$sort": {"x": 1, "_id": -1}}):
        for client in seeded:
            got = list(client.aggregate([{"$documents": docs}, window, behind]))
            assert len(got) == 4
        ours, theirs = (
            repr(list(c.aggregate([{"$documents": docs}, window, behind]))) for c in seeded
        )
        assert ours == theirs
