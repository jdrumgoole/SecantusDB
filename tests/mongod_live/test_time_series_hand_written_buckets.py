"""Buckets a client writes by hand, and dates around a bucket's limits,
against mongod 8.2.

`system.buckets.<name>` takes writes like any collection, so what a bucket
holds is what a client put there. mongod checks a compressed column's layout
in every message (378), holds inserts and updates to the buckets' validator
(121), and reads what is left one measurement at a time under named errors.
Here a column of a few kilobytes could take the server's memory, a deeply
nested one its stack, and an update could write any shape at all
(measured 8.2.11, 2026-12-29).

From 8.2.12 (SERVER-118985) mongod also holds a bucket to its own contents:
its times, counts, minima and maxima. The tests of reading a bucket that is
wrong write it with `bypassDocumentValidation`, which stores it on either.
"""

from __future__ import annotations

import copy
import datetime as dt
import re
import struct
import time
from typing import Any

import pytest
from bson import Binary, Code, Int64, ObjectId
from bson.datetime_ms import DatetimeMS
from pymongo.errors import OperationFailure

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same

T = dt.datetime(2024, 1, 1)
_MS = int((T - dt.datetime(1970, 1, 1)).total_seconds() * 1000)
_ID = ObjectId("659200800000000000000001")
_OTHER = ObjectId("659200800000000000000002")


def lit(value: int) -> bytes:
    return b"\x10\0" + struct.pack("<i", value)


def date(ms: int = 0) -> bytes:
    return b"\x09\0" + struct.pack("<q", _MS + ms)


def deltas(control: int, *blocks: int) -> bytes:
    return bytes([control]) + b"".join(struct.pack("<Q", b) for b in blocks)


def column(*parts: bytes) -> Binary:
    return Binary(b"".join(parts) + b"\0", 7)


def repeated(blocks: int) -> bytes:
    """`blocks` runs of the last value, 30,720 values each."""
    return deltas(0x8F, *[0xFF] * 16) * blocks


def nested(depth: int) -> Binary:
    """An interleaved section whose reference object nests `depth` deep."""
    inner = b"\x10a\0" + struct.pack("<i", 1)
    heads, size = [], 4 + len(inner) + 1
    for _ in range(depth):
        heads.append(b"\x03a\0" + struct.pack("<i", size))
        size += 8
    ref = struct.pack("<i", size) + b"".join(reversed(heads)) + inner + b"\0" * (depth + 1)
    return column(b"\xf1" + ref, deltas(0x80, 0xE), b"\0")


def bucket(version: Any = 2, data: dict | None = None, **control: Any) -> dict:
    return {
        "_id": _ID,
        "control": {"version": version, "min": {"t": T}, "max": {"t": T}, **control},
        "data": data
        if data is not None
        else {"t": column(date(), date(1)), "x": column(lit(1), lit(2))},
    }


def both(rust: Any, mongod: Any, name: str, run: Any) -> None:
    got = []
    for client in (rust, mongod):
        client.drop_database(name)
        got.append(run(client[name]))
    same(*got)


def store(buckets: Any, doc: dict) -> None:
    buckets.database.get_collection(buckets.name).insert_many(
        [copy.deepcopy(doc)], bypass_document_validation=True
    )


def _of_reopening(stat: str) -> bool:
    return "eopen" in stat or stat in ("numBucketsFrozen", "numBucketsQueried")


def series(db: Any, name: str = "ts") -> Any:
    db.create_collection(name, timeseries={"timeField": "t", "metaField": "m"})
    return db[f"system.buckets.{name}"]


def needs_strict(mongod: Any) -> None:
    """The reference is a mongod that checks a bucket's contents. CI's is."""
    if mongod.server_info()["versionArray"][:3] < [8, 2, 12]:
        pytest.skip("mongod before 8.2.12 holds a bucket to its schema alone (SERVER-118985)")


def any_field(answer: Any) -> Any:
    """mongod checks a bucket's fields in the order of a hash seeded for each
    process, so which of several it names first is not an answer."""
    if isinstance(answer, str):
        return re.sub(r"(count for field )'\w+'", r"\1'F'", answer)
    if isinstance(answer, tuple):
        return tuple(any_field(a) for a in answer)
    return answer


_REF = struct.pack("<i", 19) + b"\x10a\0\1\0\0\0\x10b\0\1\0\0\0\0"
COLUMNS: dict[str, bytes] = {
    "valid": lit(1) + b"\0",
    "only the end": b"\0",
    "empty": b"",
    "no end": lit(1),
    "bytes after the end": lit(1) + b"\0\0",
    "deltas": lit(1) + deltas(0x80, 0xE) + b"\0",
    "deltas with no literal": deltas(0x80, 0xE) + b"\0",
    "selector 0": lit(1) + deltas(0x80, 0) + b"\0",
    "a short block": lit(1) + b"\x80\1\2\0",
    "an unknown control": lit(1) + b"\x70" + b"\0" * 9,
    "a literal with a name": b"\x10ab\0\1\0\0\0\0",
    "a string of a bad length": b"\x02\0\xff\0\0\0a\0\0",
    "a boolean of 2": b"\x08\0\2\0",
    "an unknown type": b"\x20\0\0",
    "a string not UTF-8": b"\x02\0\3\0\0\0\xff\xff\0\0",
    "a column in a column": b"\x05\0" + struct.pack("<i", 1) + b"\7\0" + b"\0",
    "interleaved": b"\xf1" + _REF + deltas(0x80, 0xE) * 2 + b"\0\0",
    "interleaved with no end": b"\xf1" + _REF + deltas(0x80, 0xE) * 2 + b"\0",
    "interleaved in interleaved": b"\xf1" + _REF + b"\xf1" + _REF + b"\0\0",
    "interleaved cut short": b"\xf1" + _REF[:-3],
    "200 deep": bytes(nested(199)),
    "201 deep": bytes(nested(200)),
    "202 deep": bytes(nested(201)),
}


def test_a_columns_layout_is_checked_in_every_message(rust_mongo: Any, mongod: Any) -> None:
    """On any collection, in any command, before anything of it runs."""

    def run(db: Any) -> dict:
        out = {}
        for name, raw in COLUMNS.items():
            b = Binary(raw, 7)
            out[name] = mongo_answer(
                lambda b=b, name=name: db.command("insert", "c", documents=[{"_id": name, "a": b}])[
                    "n"
                ]
            )
        bad = Binary(b"\xff\xff", 7)
        for name, call in {
            "a batch": lambda: db.command(
                "insert", "d", documents=[{"_id": 1}, {"a": bad, "_id": 2}]
            ),
            "a path": lambda: db.command(
                "insert", "d", documents=[{"_id": 1, "a": {"b": [0, {"c": bad}]}}]
            ),
            "a filter": lambda: db.command("find", "d", filter={"a": bad}),
            "a pipeline": lambda: db.command(
                "aggregate", "d", pipeline=[{"$project": {"a": {"$literal": bad}}}], cursor={}
            ),
            "an update": lambda: db.command(
                "update", "d", updates=[{"q": {}, "u": {"$set": {"a": bad}}}]
            ),
        }.items():
            out[name] = mongo_answer(lambda call=call: call()["ok"])
        out["stored"] = db.d.count_documents({})
        return out

    both(rust_mongo, mongod, "hw_layout", run)


UPDATES: dict[str, Any] = {
    "unset control": {"$unset": {"control": 1}},
    "a scalar column": {"$set": {"data.x": 5}},
    "count 0": {"$set": {"control.count": 0}},
    "a field of its own": {"$set": {"zz": 1}},
    "a control min": {"$set": {"control.min.x": 0}},
    "replace": {"a": 1},
    "pipeline": [{"$set": {"zz": 1}}],
}


@pytest.mark.parametrize("bypass", [False, True])
def test_an_update_of_a_bucket_is_validated(rust_mongo: Any, mongod: Any, bypass: bool) -> None:
    if not bypass:
        needs_strict(mongod)

    def run(db: Any) -> dict:
        buckets = series(db)
        db.ts.insert_many([{"_id": i, "t": T, "x": x} for i, x in enumerate((1, 5))])
        good = {**buckets.find_one(), "_id": _ID}
        buckets.delete_many({})
        buckets.insert_one(good)
        out = {}
        for name, u in UPDATES.items():
            for upsert in (False, True):
                q = {"_id": _OTHER if upsert else good["_id"]}
                reply = db.command(
                    "update",
                    buckets.name,
                    updates=[{"q": q, "u": u, "upsert": upsert}],
                    bypassDocumentValidation=bypass,
                )
                errors = [(e["code"], any_field(e["errmsg"])) for e in reply.get("writeErrors", [])]
                out[f"{name} upsert={upsert}"] = (reply["n"], errors)
                buckets.delete_many({"_id": {"$ne": good["_id"]}}, comment="reset")
                if not errors and not upsert:
                    buckets.delete_many({})
                    buckets.insert_one(good)
            out[f"{name} findAndModify"] = mongo_answer(
                lambda u=u: db.command(
                    "findAndModify",
                    buckets.name,
                    query={"_id": good["_id"]},
                    update=u,
                    bypassDocumentValidation=bypass,
                )["ok"]
            )
            out[f"{name} findAndModify"] = any_field(out[f"{name} findAndModify"])
            buckets.delete_many({})
            buckets.insert_one(good)
        return out

    both(rust_mongo, mongod, f"hw_update_{bypass}".lower(), run)


BUCKETS: dict[str, dict] = {
    "good": bucket(),
    "version 9": bucket(9),
    "version 0": bucket(0),
    "version 2.5": bucket(2.5),
    "version 1 on columns": bucket(1),
    "version 2 on objects": bucket(2, {"t": {"0": T}, "x": {"0": 1}}),
    "a scalar column": bucket(2, {"t": column(date()), "x": 5}),
    "no time column": bucket(2, {"x": column(lit(1))}),
    "no data": bucket(2, {}),
    "a column too short": bucket(2, {"t": column(date(), date(1)), "x": column(lit(1))}),
    "a column too long": bucket(2, {"t": column(date()), "x": column(lit(1), lit(2))}),
    "a count too low": bucket(count=1),
    "times that are not": bucket(2, {"t": column(lit(1)), "x": column(lit(1))}),
    "a scale on an integer": bucket(
        2, {"t": column(date()), "x": column(lit(1), deltas(0xD0, 0x2E))}
    ),
    "selector 0": bucket(2, {"t": column(date(), date(1)), "x": column(lit(1), deltas(0x80, 0))}),
    "no literal": bucket(2, {"t": column(date()), "x": column(deltas(0x80, 0x2E))}),
    "no streams": bucket(2, {"t": column(date()), "x": column(b"\xf1\5\0\0\0\0\0")}),
    "the meta field": bucket(2, {"t": column(date()), "m": column(lit(9))}),
    "v1": bucket(1, {"t": {"0": T}, "x": {"0": 1}}),
    "v1 in an array": bucket(1, {"t": {"0": T}, "x": [1]}),
    "v1 a huge row": bucket(1, {"t": {"0": T}, "x": {"999999999": 1}}),
    "v1 rows out of order": bucket(
        1, {"t": {"0": T, "1": T, "2": T}, "x": {"1": 7, "0": 8, "2": 9}}
    ),
    "v1 named rows": bucket(1, {"t": {"a": T, "b": T}, "x": {"a": 1, "b": 2}}),
    "v1 a value past the rows": bucket(1, {"t": {"0": T, "1": T}, "x": {"0": 1, "1": 2, "2": 3}}),
    "v1 no rows": bucket(1, {"t": {}, "x": {}}),
    "v1 a time not a date": bucket(1, {"t": {"0": 5}, "x": {"0": 1}}),
    "v1 a scalar column": bucket(1, {"t": {"0": T}, "x": 4}),
}


@pytest.mark.parametrize("name", BUCKETS)
def test_a_hand_written_bucket_is_read_and_reopened(
    rust_mongo: Any, mongod: Any, name: str
) -> None:
    """What its measurements are, or the error reading them; then what an
    insert its window covers does with it."""
    needs_strict(mongod)

    def run(db: Any) -> dict:
        buckets = series(db)
        store(buckets, BUCKETS[name])
        out: dict[str, Any] = {"read": mongo_answer(lambda: list(db.ts.find({}, {"_id": 0})))}
        out["project"] = mongo_answer(
            lambda: list(db.ts.aggregate([{"$project": {"x": 1, "_id": 0}}]))
        )
        out["insert"] = mongo_answer(lambda: db.ts.insert_one({"t": T, "x": 4}).acknowledged)
        out["buckets"] = buckets.count_documents({})
        stats = db.command("collStats", "ts")["timeseries"]
        out["reopened"] = {k: v for k, v in stats.items() if _of_reopening(k)}
        # An uncompressed bucket is compressed where it is, reopened or not.
        out["version"] = buckets.find_one({"_id": _ID})["control"]["version"]
        return out

    both(rust_mongo, mongod, "hw_read", run)


def test_a_column_of_many_values_is_read_as_far_as_asked(rust_mongo: Any, mongod: Any) -> None:
    """A bucket of 614,401 measurements in 5 KB, over many batches."""

    def run(db: Any) -> dict:
        data = {"t": column(date(), repeated(20)), "x": column(lit(7), repeated(20))}
        store(series(db), bucket(2, data, count=614401))
        group = [{"$group": {"_id": "$x", "n": {"$sum": 1}}}]
        return {
            "limit": list(db.ts.find({}, {"_id": 0}).limit(3)),
            "skip": list(db.ts.find({}, {"_id": 0}).skip(614399)),
            "group": list(db.ts.aggregate([{"$match": {"x": {"$gt": 1}}}, *group])),
            "read": sum(1 for _ in db.ts.find({}, {"x": 1, "_id": 0}, batch_size=100_000)),
        }

    both(rust_mongo, mongod, "hw_many", run)


def test_a_column_costs_no_more_than_what_is_read_of_it(rust_mongo: Any) -> None:
    """3.7 thousand million values in 15 MB: a server that decoded them
    first would run out of memory."""
    rust_mongo.drop_database("hw_huge")
    db = rust_mongo["hw_huge"]
    data = {"t": column(date()), "x": column(lit(7), repeated(120_000))}
    store(series(db), bucket(2, data))
    began = time.monotonic()
    assert [d["x"] for d in db.ts.find()] == [7]
    assert time.monotonic() - began < 10
    rust_mongo.drop_database("hw_huge")


_DATES = {
    "long before": -86_400_000 * 200,
    "just before 1970": -1,
    "1970": 0,
    "in the first hour": 1_800_000,
    "1971": 86_400_000 * 400,
    "just before 2038": (2**31 - 1) * 1000 - 1,
    "the last 32-bit second": (2**31 - 1) * 1000 + 999,
    "past it": 2**31 * 1000,
    "the last _id second": (2**32 - 1) * 1000,
    "within it": (2**32 - 1) * 1000 + 999,
    "past an _id": 2**32 * 1000,
    "2107": 2**32 * 1000 + 86_400_000 * 400,
    "the least": -(2**63),
    "the greatest": 2**63 - 1,
}


@pytest.mark.parametrize("extended", [False, True])
def test_a_date_no_bucket_id_can_hold_still_filters(
    rust_mongo: Any, mongod: Any, extended: bool
) -> None:
    """Every comparison with dates around a bucket `_id`'s 32 bits of
    seconds, on data inside them and (`extended`) outside them."""

    def run(db: Any) -> dict:
        series(db)
        dates = [dt.datetime(1970, 1, 1), T, dt.datetime(2037, 2, 7)]
        if extended:
            dates += [dt.datetime(1950, 1, 1), dt.datetime(2150, 1, 1)]
        db.ts.insert_many([{"t": d} for d in dates])
        return {
            f"{op} {name}": mongo_answer(
                lambda op=op, ms=ms: sorted(
                    d["t"] for d in db.ts.find({"t": {op: DatetimeMS(Int64(ms))}}, {"_id": 0})
                )
            )
            for name, ms in _DATES.items()
            for op in ("$gt", "$gte", "$lt", "$lte", "$eq")
        }

    both(rust_mongo, mongod, f"hw_dates_{extended}".lower(), run)


def test_a_date_whose_bucket_would_overflow_is_refused(rust_mongo: Any, mongod: Any) -> None:
    """A bucket's span past the last or first date: every command that works
    out which buckets to look at says so."""
    first, last = DatetimeMS(Int64(-(2**63))), DatetimeMS(Int64(2**63 - 1))
    late = {"t": {"$gt": first}}

    def run(db: Any) -> dict:
        series(db)
        db.create_collection("h", timeseries={"timeField": "t", "granularity": "hours"})
        db.create_collection("none", timeseries={"timeField": "t"})
        db.ts.insert_one({"t": T, "x": 1})
        db.h.insert_one({"t": T, "x": 1})

        def aggregate(*stages: dict) -> Any:
            return lambda: len(list(db.ts.aggregate(list(stages))))

        def find(q: dict, coll: str = "ts") -> Any:
            return lambda: len(list(db[coll].find(q)))

        def deleted(q: dict) -> Any:
            return lambda: db.command("delete", "ts", deletes=[{"q": q, "limit": 0}]).get(
                "writeErrors"
            )

        calls = {
            "hours": find(late, "h"),
            "no buckets": find(late, "none"),
            "just inside": find({"t": {"$gt": DatetimeMS(Int64(-(2**63) + 3_600_000))}}),
            "just outside": find({"t": {"$gt": DatetimeMS(Int64(-(2**63) + 3_599_999))}}),
            "$or": find({"$or": [{"x": 1}, late]}),
            "both": find({"t": {"$gt": first, "$lt": last}}),
            "the other first": find({"$and": [{"t": {"$lt": last}}, late]}),
            "$in": find({"t": {"$in": [first]}}),
            "$not": find({"t": {"$not": {"$gt": first}}}),
            "$nor": find({"$nor": [late]}),
            "$ne": find({"t": {"$ne": first}}),
            "another field": find({"x": {"$gt": first}}),
            "$expr": find({"$expr": {"$gt": ["$t", first]}}),
            "$match": aggregate({"$match": late}),
            "after $project": aggregate({"$project": {"t": 1}}, {"$match": late}),
            "after $set": aggregate({"$set": {"z": 1}}, {"$match": late}),
            "$lookup": lambda: len(
                list(
                    db.h.aggregate(
                        [{"$lookup": {"from": "ts", "pipeline": [{"$match": late}], "as": "o"}}]
                    )
                )
            ),
            "$lookup that takes a variable": lambda: len(
                list(
                    db.h.aggregate(
                        [
                            {
                                "$lookup": {
                                    "from": "ts",
                                    "let": {"y": "$x"},
                                    "pipeline": [
                                        {"$match": {**late, "$expr": {"$eq": ["$x", "$$y"]}}}
                                    ],
                                    "as": "o",
                                }
                            }
                        ]
                    )
                )
            ),
            "$graphLookup": lambda: len(
                list(
                    db.h.aggregate(
                        [
                            {
                                "$graphLookup": {
                                    "from": "ts",
                                    "startWith": "$x",
                                    "connectFromField": "x",
                                    "connectToField": "x",
                                    "restrictSearchWithMatch": late,
                                    "as": "o",
                                }
                            }
                        ]
                    )
                )
            ),
            "count": lambda: db.command("count", "ts", query=late)["n"],
            "distinct": lambda: db.ts.distinct("x", late),
            "explain": lambda: db.command("explain", {"find": "ts", "filter": late})["ok"],
            "delete": deleted(late),
            "index": lambda: db.ts.create_index("x", partialFilterExpression=late),
        }
        return {name: mongo_answer(call) for name, call in calls.items()}

    both(rust_mongo, mongod, "hw_overflow", run)


def test_a_bypassed_bucket_still_needs_its_key(rust_mongo: Any, mongod: Any) -> None:
    """`bypassDocumentValidation` lets a client store a document that is no
    bucket, but not one without the `control.min` time it is keyed by."""
    shapes: dict[str, dict] = {
        "nothing": {},
        "a scalar control": {"control": 5},
        "no min": {"control": {}},
        "a scalar min": {"control": {"min": 5}},
        "no time in it": {"control": {"min": {"x": 1}}},
        "a time not a date": {"control": {"min": {"t": 5}}},
        "a min alone": {"control": {"min": {"t": T}}},
    }

    def run(db: Any) -> dict:
        name = series(db).name
        out = {}
        for shape, d in shapes.items():
            for command in (
                {"insert": name, "documents": [{"_id": _ID, **d}]},
                {"update": name, "updates": [{"q": {"_id": _ID}, "u": d, "upsert": True}]},
                {"findAndModify": name, "query": {"_id": _ID}, "update": d, "upsert": True},
            ):
                kind = next(iter(command))
                reply = mongo_answer(
                    lambda c=command: [
                        (e["code"], e["errmsg"])
                        for e in db.command({**c, "bypassDocumentValidation": True}).get(
                            "writeErrors", []
                        )
                    ]
                )
                out[f"{shape} {kind}"] = (reply, db[name].count_documents({}))
                db[name].delete_many({})
        return out

    both(rust_mongo, mongod, "hw_bypass", run)


def _changed(base: dict, *changes: tuple[str, Any]) -> dict:
    """`base` with the values at dotted paths set, or with `...` removed."""
    out = copy.deepcopy(base)
    for path, value in changes:
        *parents, last = path.split(".")
        at = out
        for p in parents:
            at = at[p]
        if value is ...:
            del at[last]
        else:
            at[last] = value
    return out


def _uncompressed(*changes: tuple[str, Any]) -> dict:
    ends = {"t": T, "x": 1}
    base = {
        "_id": _ID,
        "control": {"version": 1, "min": dict(ends), "max": dict(ends)},
        "data": {"t": {"0": T}, "x": {"0": 1}},
    }
    return _changed(base, *changes)


_MINUTE = dt.timedelta(minutes=1)
#: The collection each bucket goes to, and what is changed in a good one.
CONTENTS: dict[str, tuple[str, list[tuple[str, Any]]]] = {
    "a copy": ("ts", []),
    "version 2.5": ("ts", [("control.version", 2.5)]),
    "version 2.0": ("ts", [("control.version", 2.0)]),
    "a long version": ("ts", [("control.version", Int64(2))]),
    "no version": ("ts", [("control.version", ...)]),
    "version 9 and a wrong min": ("ts", [("control.version", 9), ("control.min.x", 3)]),
    "a count that wraps": ("ts", [("control.count", Int64(2**32 + 2))]),
    "count 2.5": ("ts", [("control.count", 2.5)]),
    "count true": ("ts", [("control.count", True)]),
    "a wrong count": ("ts", [("control.count", 7)]),
    "a wrong min": ("ts", [("control.min.x", 3)]),
    "a wrong max": ("ts", [("control.max.x", 3)]),
    "a min of another number type": ("ts", [("control.min.x", 1.0)]),
    "a min of another type": ("ts", [("control.min.x", "a" * 200)]),
    "a max that is an array": ("ts", [("control.max.x", [1, "z"])]),
    "a min of a field with no data": ("ts", [("control.min.zz", 1)]),
    "no min": ("ts", [("control.min", ...)]),
    "a control array": ("ts", [("control", [1])]),
    "a data array": ("ts", [("data", [1])]),
    "a max before the min": ("ts", [("control.max.t", T - _MINUTE)]),
    "a max past the span": ("ts", [("control.max.t", T + _MINUTE * 6000)]),
    "a min that is not the _id's": ("ts", [("control.min.t", T + _MINUTE)]),
    "times not a column": ("ts", [("data.t", 5)]),
    "a column of no values": ("ts", [("data.x", Binary(b"\0", 7))]),
    "a copy of objects": ("objects", []),
    "an object's fields in another order": ("objects", [("control.min.x", {"b": 2, "a": 1})]),
    "a wrong value in an object": ("objects", [("control.min.x", {"a": 1, "b": 1})]),
    "a wrong name in an object": ("objects", [("control.min.x", {"a": 1, "c": 2})]),
    "a copy of mixed types": ("mixed", []),
    "mixed types the wrong way": ("mixed", [("control.min.x", "s"), ("control.max.x", 1)]),
    "a copy under a collation": ("collated", []),
    "equal under the collation": ("collated", [("control.min.x", "A")]),
    "wrong under the collation": ("collated", [("control.min.x", "B")]),
}
UNCOMPRESSED: dict[str, dict] = {
    "good": _uncompressed(),
    "no times": _uncompressed(("data.t", {})),
    "no values": _uncompressed(("data.x", {})),
    "a column that is an array": _uncompressed(("data.x", [1])),
    "a wrong min": _uncompressed(("control.min.x", 0)),
    "a wrong max": _uncompressed(("control.max.x", {"a": [1, "s"]})),
    "a time that is not one": _uncompressed(("data.t", {"0": T, "1": 5})),
    "a wrong latest time": _uncompressed(("control.max.t", T + _MINUTE)),
    "a row named +1": _uncompressed(("data.x", {"+1": 1})),
    "a row past an int": _uncompressed(("data.x", {"99999999999": 1})),
    "a row with no name": _uncompressed(("data.x", {"": 1})),
    "no time column": _uncompressed(("data.t", ...)),
    "a column under another name": _uncompressed(("data", {"t": {"0": T}, "y": {"0": 1}})),
}


def _originals(db: Any) -> dict[str, dict]:
    """A good bucket of each collection `CONTENTS` names, as `_ID`."""
    rows: dict[str, list] = {
        "ts": [1, 5],
        "objects": [{"a": 1, "b": 5}, {"b": 2, "a": 3}],
        "mixed": [1, "s"],
        "collated": ["a", "B"],
    }
    out = {}
    for name, values in rows.items():
        extra = {"collation": {"locale": "en", "strength": 1}} if name == "collated" else {}
        db.create_collection(name, timeseries={"timeField": "t", "metaField": "m"}, **extra)
        db[name].insert_many([{"_id": i, "t": T, "x": x} for i, x in enumerate(values)])
        stored = db[f"system.buckets.{name}"].find_one()
        # mongod writes the columns in the order of its hash, too.
        out[name] = {**stored, "_id": _ID, "data": dict(sorted(stored["data"].items()))}
    return out


def test_a_bucket_is_held_to_its_contents(rust_mongo: Any, mongod: Any) -> None:
    """Its times, counts, minima and maxima, on an insert."""
    needs_strict(mongod)

    def run(db: Any) -> dict:
        good = _originals(db)
        docs = {n: (c, _changed(good[c], *how)) for n, (c, how) in CONTENTS.items()}
        docs |= {f"uncompressed {n}": ("ts", d) for n, d in UNCOMPRESSED.items()}
        out = {}
        for name, (coll, doc) in docs.items():
            buckets = db[f"system.buckets.{coll}"]
            reply = db.command("insert", buckets.name, documents=[doc])
            out[name] = [
                (e["code"], any_field(e["errmsg"]), e.get("errInfo"))
                for e in reply.get("writeErrors", [])
            ]
            buckets.delete_many({"_id": _ID})
        return out

    both(rust_mongo, mongod, "hw_contents", run)


def test_every_way_of_writing_a_bucket_is_checked(rust_mongo: Any, mongod_rs: Any) -> None:
    """`bulkWrite`, `applyOps` and a transaction as much as a plain write."""
    needs_strict(mongod_rs)

    def run(db: Any) -> dict:
        good = _originals(db)["ts"]
        bad = _changed(good, ("control.min.x", 3))
        buckets = db["system.buckets.ts"]
        buckets.delete_many({})
        buckets.insert_one({**good, "_id": _OTHER})
        ns = f"{db.name}.{buckets.name}"
        wrong = {"$set": {"control.min.x": 3}}
        admin = db.client.admin

        def bulk(op: dict) -> Any:
            reply = admin.command("bulkWrite", 1, ops=[op], nsInfo=[{"ns": ns}])
            return [
                (r["ok"], r.get("code"), r.get("errmsg")) for r in reply["cursor"]["firstBatch"]
            ]

        def apply(entry: dict) -> Any:
            try:
                reply = admin.command("applyOps", [{"ns": ns, **entry}])
            except OperationFailure as e:
                reply = e.details
            keys = ("ok", "applied", "results", "code", "errmsg", "errInfo")
            return {k: reply[k] for k in keys if k in reply}

        def in_transaction(command: dict) -> Any:
            with db.client.start_session() as session:
                session.start_transaction()
                reply = db.command(command, session=session)
                errors = [(e["code"], e["errmsg"]) for e in reply.get("writeErrors", [])]
                committed = mongo_answer(session.commit_transaction)
                return errors or committed

        calls = {
            "bulk insert": lambda: bulk({"insert": 0, "document": bad}),
            "bulk update": lambda: bulk({"update": 0, "filter": {}, "updateMods": wrong}),
            "applyOps insert": lambda: apply({"op": "i", "o": bad}),
            "applyOps replace": lambda: apply({"op": "u", "o2": {"_id": _ID}, "o": bad}),
            "applyOps good": lambda: apply({"op": "i", "o": good}),
            "transaction insert": lambda: in_transaction(
                {"insert": buckets.name, "documents": [good]}
            ),
            "transaction bad insert": lambda: in_transaction(
                {"insert": buckets.name, "documents": [bad]}
            ),
            "transaction bad update": lambda: in_transaction(
                {"update": buckets.name, "updates": [{"q": {}, "u": wrong}]}
            ),
            "transaction delete": lambda: in_transaction(
                {"delete": buckets.name, "deletes": [{"q": {"_id": _ID}, "limit": 1}]}
            ),
        }
        out = {}
        for name, call in calls.items():
            out[name] = (mongo_answer(call), buckets.count_documents({}))
            buckets.delete_many({"_id": _ID})
        return out

    both(rust_mongo, mongod_rs, "hw_ways", run)


@pytest.mark.parametrize("lax", [False, True])
def test_a_bucket_is_reopened_when_its_contents_are_right(
    rust_mongo: Any, mongod: Any, lax: bool
) -> None:
    """An insert goes into a stored bucket only if that passes the check."""
    needs_strict(mongod)
    ends = {"min": {"t": T, "x": 1}, "max": {"t": T, "x": 2}}
    whole = {"t": column(date(), date()), "x": column(lit(1), lit(2))}
    rows = {"t": {"0": T, "1": T}, "x": {"0": 1, "1": 2}}
    shapes = {
        "compressed": bucket(2, whole, count=2, **ends),
        "out of order": bucket(3, whole, count=2, **ends),
        "uncompressed": bucket(1, rows, **ends),
        "a wrong max": bucket(2, whole, count=2, min=ends["min"], max={"t": T, "x": 9}),
        "closed": bucket(2, whole, count=2, closed=True, **ends),
        "said not to be closed": bucket(2, whole, count=2, closed=False, **ends),
        "uncompressed, not closed": bucket(1, rows, closed=False, **ends),
        "uncompressed, a wrong max": bucket(1, rows, min=ends["min"], max={"t": T, "x": 9}),
    }

    def run(db: Any) -> dict:
        admin = db.client.admin
        buckets = series(db)
        out = {}
        flag = "timeseriesDisableStrictBucketValidator"
        admin.command("setParameter", 1, **{flag: lax})
        try:
            for name, doc in shapes.items():
                store(buckets, doc)
                db.ts.insert_one({"t": T, "x": 4})
                stats = db.command("collStats", "ts")["timeseries"]
                control = dict((buckets.find_one({"_id": _ID}) or {})["control"])
                del control["min"], control["max"]
                out[name] = (
                    list(control.items()),
                    buckets.count_documents({}),
                    sorted(d["x"] for d in db.ts.find()),
                    {k: v for k, v in stats.items() if _of_reopening(k)},
                )
                buckets.delete_many({})
        finally:
            admin.command("setParameter", 1, **{flag: False})
        return out

    both(rust_mongo, mongod, "hw_reopen", run)


def test_the_check_of_contents_can_be_turned_off(rust_mongo: Any, mongod: Any) -> None:
    needs_strict(mongod)
    name = "timeseriesDisableStrictBucketValidator"

    def run(db: Any) -> dict:
        admin = db.client.admin
        bad = _changed(_originals(db)["ts"], ("control.min.x", 3))
        out = {"default": admin.command("getParameter", 1, **{name: 1})[name]}
        admin.command("setParameter", 1, **{name: True})
        try:
            for shape, doc in {
                "contents": bad,
                "schema": _changed(bad, ("_id", _OTHER), ("control.zz", 1)),
            }.items():
                reply = db.command("insert", "system.buckets.ts", documents=[doc])
                out[shape] = [(e["code"], e["errmsg"]) for e in reply.get("writeErrors", [])]
        finally:
            admin.command("setParameter", 1, **{name: False})
        return out

    both(rust_mongo, mongod, "hw_lax", run)


@pytest.mark.parametrize("how", ["update", "delete"])
@pytest.mark.parametrize("through", ["bulkWrite", "applyOps"])
def test_a_measurement_does_not_join_a_bucket_changed_under_it(
    rust_mongo: Any, mongod: Any, how: str, through: str
) -> None:
    """The server's memory of an open bucket goes when a client writes it: a
    measurement went into one just closed."""

    def run(db: Any) -> Any:
        buckets = series(db)
        ns = f"{db.name}.{buckets.name}"
        db.ts.insert_one({"_id": 1, "t": T, "m": 1, "x": 1})
        key = {"_id": buckets.find_one()["_id"]}
        closed = {"$set": {"control.closed": True}}
        if through == "bulkWrite":
            op = (
                {"update": 0, "filter": key, "updateMods": closed}
                if how == "update"
                else {"delete": 0, "filter": key}
            )
            db.client.admin.command("bulkWrite", 1, ops=[op], nsInfo=[{"ns": ns}])
        else:
            diff = {"$v": 2, "diff": {"scontrol": {"i": {"closed": True}}}}
            entry = {"op": "u", "o2": key, "o": diff} if how == "update" else {"op": "d", "o": key}
            db.client.admin.command("applyOps", [{"ns": ns, **entry}])
        db.ts.insert_one({"_id": 2, "t": T, "m": 1, "x": 2})
        return buckets.count_documents({}), sorted(d["x"] for d in db.ts.find())

    both(rust_mongo, mongod, "hw_forget", run)


def test_code_with_scope_fails_a_time_series_insert(rust_mongo: Any, mongod: Any) -> None:
    """A column holds none (SERVER-129139): an ordered insert stores nothing.
    In the meta field, or inside another value, it is stored."""
    needs_strict(mongod)
    code = Code("a", {"b": 1})

    def run(db: Any) -> dict:
        series(db)
        good = {"t": T, "m": 1, "x": 1}
        out = {}
        for name, docs in {
            "a value": [good, {**good, "x": code}],
            "the meta": [{**good, "m": code}],
            "inside a value": [{**good, "x": {"y": code}}],
        }.items():
            for command in ("insert", "bulkWrite"):
                docs = [{"_id": i, **d} for i, d in enumerate(docs)]
                if command == "insert":
                    call = lambda docs=docs: db.command("insert", "ts", documents=docs)["n"]  # noqa: E731
                else:
                    call = lambda docs=docs: db.client.admin.command(  # noqa: E731
                        "bulkWrite",
                        1,
                        ops=[{"insert": 0, "document": d} for d in docs],
                        nsInfo=[{"ns": f"{db.name}.ts"}],
                    )["nInserted"]
                out[f"{name} {command}"] = (mongo_answer(call), db.ts.count_documents({}))
                db["system.buckets.ts"].delete_many({})
        column = Binary(b"\x0f\0" + struct.pack("<i", 18) + b"\2\0\0\0a\0\5\0\0\0\0\0", 7)
        db.src.insert_one({"_id": 1, "t": T, "x": code})
        into = {"db": db.name, "coll": "made", "timeseries": {"timeField": "t"}}
        failed = mongo_answer(lambda: len(list(db.src.aggregate([{"$out": into}]))))
        out["$out"] = (*failed[:2], re.sub(r"agg_out\.[0-9a-f-]+", "agg_out", str(failed[2])))
        out["in a column"] = mongo_answer(
            lambda: db.command("insert", "c", documents=[{"_id": 1, "a": column}])["n"]
        )
        return out

    both(rust_mongo, mongod, "hw_code", run)
