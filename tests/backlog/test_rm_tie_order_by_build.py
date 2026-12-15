"""Documents whose sort keys tie, in the order each platform's mongod leaves
them (RM-10037 and RM-10038, found 2026-12-15 working RM-10036; RM-10039).

mongod sorts with its C++ library's `std::sort`, which is not stable, so the
order of tied documents is the library's: libstdc++'s on Linux, libc++'s on
macOS (RM-526), Microsoft's (MSVC STL) on Windows. Before 2026-12-15 the
Windows build of this server sorted as libstdc++ does, and `$sortArray`
sorted stably on every platform. Measured on mongod 8.2.11 for Windows
(Windows 11 build 26300): `find().sort({k: 1})` over n documents
`{_id: i, k: (7 i) % 3}` begins `0, 27, 15, 3, 30, ...` for 40 and
`0, 66, 69, 3, 36, ...` for 100, exactly what MSVC 14.44's own `std::sort`
leaves; `$sortArray` over the same 40 elements leaves them the same way.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import only_on

SIZES = (20, 40, 100, 300)


def _fill(client: Any, n: int) -> Any:
    client.drop_database("rmties")
    coll = client.rmties[f"c{n}"]
    coll.insert_many([{"_id": i, "k": (i * 7) % 3} for i in range(n)])
    return coll


def _orders(client: Any, n: int) -> dict:
    coll = _fill(client, n)
    top = {"n": 40, "sortBy": {"k": 1}, "output": "$_id"}
    return {
        "find": [d["_id"] for d in coll.find({}, {"_id": 1}).sort("k", 1)],
        "find limit": [d["_id"] for d in coll.find({}, {"_id": 1}).sort("k", 1).limit(37)],
        "$sort": [
            d["_id"] for d in coll.aggregate([{"$addFields": {"z": 1}}, {"$sort": {"k": -1}}])
        ],
        "$sort $limit": [
            d["_id"]
            for d in coll.aggregate([{"$addFields": {"z": 1}}, {"$sort": {"k": 1}}, {"$limit": 37}])
        ],
        "$topN": next(coll.aggregate([{"$group": {"_id": None, "t": {"$topN": top}}}]))["t"],
        "$bottomN": next(coll.aggregate([{"$group": {"_id": None, "t": {"$bottomN": top}}}]))["t"],
    }


@pytest.mark.backlog_fixed("RM-10037")
@pytest.mark.parametrize("n", SIZES)
def test_tied_documents_come_where_mongod_for_windows_leaves_them(
    rust_mongo: Any, mongod: Any, n: int
) -> None:
    """A blocking sort (`find`, `$sort`, with and without a limit) and SBE's
    `$topN` / `$bottomN` leave tied documents where MSVC's `std::sort`
    does, as mongod 8.2.11 for Windows does."""
    only_on("win32", why="the Windows build sorts as MSVC's std::sort does")
    assert _orders(rust_mongo, n) == _orders(mongod, n)


def _sort_array(client: Any, n: int, by: Any) -> list:
    coll = _fill(client, n)
    pipeline = [
        {"$group": {"_id": None, "a": {"$push": {"i": "$_id", "k": "$k"}}}},
        {"$project": {"s": {"$sortArray": {"input": "$a", "sortBy": by}}}},
    ]
    return [e["i"] for e in next(coll.aggregate(pipeline))["s"]]


@pytest.mark.backlog_fixed("RM-10038")
@pytest.mark.parametrize("n", SIZES)
@pytest.mark.parametrize("by", [{"k": 1}, {"k": -1, "i": 1}], ids=["k", "k desc then i"])
def test_sort_array_leaves_ties_where_mongods_std_sort_does(
    rust_mongo: Any, mongod: Any, n: int, by: dict
) -> None:
    """`$sortArray` sorts with `std::sort` and its sort pattern as one
    comparator: past 16 tied elements (libstdc++), 24 (libc++) or 32 (MSVC)
    the order is not the input's. This server sorted stably."""
    assert _sort_array(rust_mongo, n, by) == _sort_array(mongod, n, by)


def _bucket_auto(client: Any, n: int) -> list:
    coll = _fill(client, n)
    spec = {"groupBy": "$k", "buckets": 2, "output": {"ids": {"$push": "$_id"}}}
    return list(coll.aggregate([{"$bucketAuto": spec}]))


@pytest.mark.backlog("RM-10039")
def test_bucket_auto_fills_a_bucket_as_mongod_for_windows_does(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 for Windows fills a `$bucketAuto` bucket in input order:
    `{groupBy: "$k", buckets: 2}` over 20 documents `{_id: i, k: (7 i) % 3}`
    pushes `_id`s 0, 1, 3, 4, 6, ... into the first bucket, its keys 0 and 1
    interleaved. This server pushes them in key order (0, 3, 6, ..., 1, 4,
    ...). Linux mongod is unmeasured: if it answers as Windows does, the gap
    is everywhere and `only_on` should go."""
    only_on("win32", why="measured against mongod for Windows only")
    assert _bucket_auto(rust_mongo, 20) == _bucket_auto(mongod, 20)
