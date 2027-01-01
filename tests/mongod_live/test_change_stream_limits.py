"""What a change stream sends when events are large or a stage of its pipeline
fails: the size of a batch, an event over the document limit, the fragments of
`$changeStreamSplitLargeEvent`, and the end of a stream, against mongod 8.2.
"""

from __future__ import annotations

import re
from collections.abc import Callable
from typing import Any

import bson
import pytest
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same

DB = "cs_limits"
MB = 1_000_000
SPLIT: dict = {"$changeStreamSplitLargeEvent": {}}
BOTH = {"fullDocument": "required", "fullDocumentBeforeChange": "required"}
AFTER = {"fullDocument": "required"}
#: Fails on the document whose `_id` is 3.
DIVIDES = {"$addFields": {"q": {"$divide": [1, {"$subtract": ["$documentKey._id", 3]}]}}}


def _error(error: OperationFailure) -> tuple:
    details = error.details or {}
    varies = r'cursor id \d+|_data: "\w+|Timestamp\(\d+, \d+\)|wallTime: [^,]+,'
    text = re.sub(varies, "", details["errmsg"])
    return error.code, details.get("codeName"), text, details.get("errorLabels")


def _event(event: dict) -> tuple:
    split = event.get("splitEvent")
    return event.get("operationType"), split, len(bson.encode(event)), sorted(event)


def _read(client: Any, stages: list, options: dict, first: int | None, more: int | None) -> list:
    """Every batch of a stream opened at the start of what `writes` did, and
    how the token of each stands to what was sent."""
    db = client[DB]
    seen: list = []
    token = options.get("resumeAfter")

    def batch(cursor: dict, field: str) -> None:
        nonlocal token
        events, now = cursor[field], cursor["postBatchResumeToken"]
        place = "last" if events and now == events[-1]["_id"] else "kept" if now == token else ""
        token = now
        seen.append(
            ([_event(e) for e in events], place, bool(cursor["id"]), "invalidated" in cursor)
        )

    pipeline = [{"$changeStream": options}, *stages]
    size = {} if first is None else {"batchSize": first}
    try:
        cursor = db.command("aggregate", "c", pipeline=pipeline, cursor=size)["cursor"]
        batch(cursor, "firstBatch")
        size = {} if more is None else {"batchSize": more}
        quiet = 0
        while cursor["id"] and quiet < 2:
            cursor = db.command("getMore", cursor["id"], collection="c", maxTimeMS=100, **size)[
                "cursor"
            ]
            batch(cursor, "nextBatch")
            quiet = quiet + 1 if not cursor["nextBatch"] else 0
    except OperationFailure as e:
        seen.append(_error(e))
        # The stream is gone with the event it failed on.
        if seen[:-1]:
            with pytest.raises(OperationFailure) as gone:
                db.command("getMore", cursor["id"], collection="c")
            seen.append(gone.value.code)
    return seen


def _compare(
    rust_mongo: Any,
    mongod_rs: Any,
    writes: Callable[[Any], Any],
    *stages: dict,
    options: dict | None = None,
    first: int | None = None,
    more: int | None = None,
) -> list:
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = client[DB]
        db.drop_collection("other")
        db.drop_collection("c")
        db.create_collection("c", changeStreamPreAndPostImages={"enabled": True})
        at = db.command("aggregate", "c", pipeline=[{"$changeStream": {}}], cursor={})["cursor"]
        writes(db)
        start = {"resumeAfter": at["postBatchResumeToken"], **(options or {})}
        answers.append(_read(client, list(stages), start, first, more))
    same(*answers)
    return answers[0]


def _insert(*sizes: int) -> Callable[[Any], None]:
    def go(db: Any) -> None:
        for at, size in enumerate(sizes, 1):
            db.c.insert_one({"_id": at, "a": "x" * size})

    return go


def _large_update(db: Any) -> None:
    """A small insert, a 9 MB document and its update, a small insert: with
    both images the update's event is 18 MB."""
    db.c.insert_one({"_id": 1, "a": "x" * 9 * MB})
    db.c.insert_one({"_id": 2})
    db.c.update_one({"_id": 1}, {"$set": {"b": 1}})
    db.c.insert_one({"_id": 3})


@pytest.mark.parametrize("more", [None, 1, 2])
@pytest.mark.parametrize("sizes", [(7 * MB,) * 3, (9 * MB,) * 3, (10, 16 * MB, 10)])
def test_a_batch_stays_under_the_limit(
    rust_mongo: Any, mongod_rs: Any, sizes: tuple, more: int | None
) -> None:
    _compare(rust_mongo, mongod_rs, _insert(*sizes), more=more)


@pytest.mark.parametrize("first", [None, 0, 1, 2, 3])
@pytest.mark.parametrize(
    "stages",
    [
        [],
        [{"$match": {"operationType": "update"}}],
        [{"$addFields": {"z": 1}}],
        [{"$unset": "fullDocumentBeforeChange"}],
        [{"$project": {"operationType": 1}}],
    ],
    ids=["none", "match", "addFields", "unset", "project"],
)
def test_an_event_too_large_to_send(
    rust_mongo: Any, mongod_rs: Any, stages: list, first: int | None
) -> None:
    """It ends the stream, unless a stage makes it smaller."""
    seen = _compare(
        rust_mongo, mongod_rs, _large_update, *stages, options=BOTH, first=first, more=first or 1
    )
    shrinks = stages and next(iter(stages[0])) in ("$unset", "$project")
    assert shrinks or any(answer[0] == 10334 for answer in seen if isinstance(answer, tuple))


@pytest.mark.parametrize("more", [None, 1])
@pytest.mark.parametrize(
    "stage",
    [
        {"$match": {"operationType": "update"}},
        {"$project": {"operationType": 1}},
        {"$unset": "fullDocumentBeforeChange"},
        {"$addFields": {"again": "$fullDocument"}},
        {"$addFields": {"z": 1}},
    ],
    ids=lambda stage: next(iter(stage)),
)
def test_a_split_comes_after_the_other_stages(
    rust_mongo: Any, mongod_rs: Any, stage: dict, more: int | None
) -> None:
    """A `$match` once dropped every fragment but the first."""
    _compare(rust_mongo, mongod_rs, _large_update, stage, SPLIT, options=BOTH, more=more)


@pytest.mark.parametrize("key", [1, "k" * 40], ids=["short token", "long token"])
def test_the_split_limits_to_the_byte(rust_mongo: Any, mongod_rs: Any, key: Any) -> None:
    """An event is split once it passes the limit with its token, and a
    fragment takes a field until it would."""

    def write(db: Any) -> None:
        db.c.insert_one({"_id": key, "a": "x" * MB, "b": "y" * 500})

    def padded(size: int) -> dict:
        copies = {f"f{i:02}": "$fullDocument.a" for i in range(15)}
        return {"$addFields": {"pad": {"$concat": [{"$literal": "z" * size}]}, **copies}}

    def arrays(size: int) -> dict:
        fifteen: list = ["$fullDocument.a"] * 15
        pad = {"$concat": [{"$literal": "z" * size}]}
        return {"$addFields": {"g": [*fifteen, pad], "h": [*fifteen, "$fullDocument.a"]}}

    [whole] = _compare(rust_mongo, mongod_rs, write, padded(0))[0][0]
    token = 183 if key == 1 else 263
    fits = 16 * 1024 * 1024 + 8 * 1024 - token - whole[2]
    for over in (0, 1):
        seen = _compare(rust_mongo, mongod_rs, write, padded(fits + over), SPLIT)
        assert (seen[0][0][0][1] is not None) == bool(over)
    # The largest `g` that shares a fragment with the small fields.
    shares = 783_971 if key == 1 else 783_649
    for over in (0, 1):
        seen = _compare(rust_mongo, mongod_rs, write, arrays(shares + over), SPLIT)
        assert seen[0][0][0][1]["of"] == 2 + over


def test_a_field_too_large_to_split(rust_mongo: Any, mongod_rs: Any) -> None:
    twice = {"$addFields": {"g": ["$fullDocument", "$fullDocument"]}}
    seen = _compare(rust_mongo, mongod_rs, _insert(10, 9 * MB), twice, SPLIT)
    assert seen[0][0] == 7182500


@pytest.mark.parametrize("first", [None, 0, 1, 2, 3])
@pytest.mark.parametrize("split", [[], [SPLIT]], ids=["whole", "split"])
def test_a_stage_that_fails_ends_the_stream(
    rust_mongo: Any, mongod_rs: Any, first: int | None, split: list
) -> None:
    """The events went out as if the stage were not there."""
    seen = _compare(
        rust_mongo, mongod_rs, _insert(1, 1, 1, 1), DIVIDES, *split, first=first, more=1
    )
    assert any(answer[0] == 2 for answer in seen if isinstance(answer, tuple))


@pytest.mark.parametrize(
    "stage",
    [
        {"$addFields": {"q": {"$add": ["$operationType", 1]}}},
        {"$project": {"q": {"$toInt": "$operationType"}}},
        {"$replaceRoot": {"newRoot": "$operationType"}},
        {"$unset": "_id"},
    ],
    ids=lambda stage: next(iter(stage)),
)
def test_other_failures(rust_mongo: Any, mongod_rs: Any, stage: dict) -> None:
    _compare(rust_mongo, mongod_rs, _insert(1), stage)


def test_resuming_after_an_event_the_pipeline_cannot_send(rust_mongo: Any, mongod_rs: Any) -> None:
    """The resume token's own event is not sent, so it may be too large; but
    the pipeline runs on it, and a stage that fails on it fails the stream."""
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = client[DB]
        db.drop_collection("c")
        db.create_collection("c", changeStreamPreAndPostImages={"enabled": True})
        with db.c.watch([{"$project": {"operationType": 1}}], max_await_time_ms=500) as stream:
            _large_update(db)
            tokens = [stream.next()["_id"] for _ in range(4)]
        db.c.insert_one({"_id": 4})
        for token, stages, options in ((tokens[2], [], BOTH), (tokens[3], [DIVIDES], AFTER)):
            answers.append(_read(client, stages, {"resumeAfter": token, **options}, None, None))
    same(answers[:2], answers[2:])
    assert len(answers[0][0][0]) == 2
    assert answers[1][0][0] == 2


@pytest.mark.parametrize("size", [None, 1, 2])
@pytest.mark.parametrize("writes", ["m", "mf", "mo", "mfm", "fmmof", "fm", "ff", "mmf"])
def test_the_token_of_a_batch(
    rust_mongo: Any, mongod_rs: Any, writes: str, size: int | None
) -> None:
    """Of writes that match, are filtered out, or are to another collection:
    a full batch ends at its last event, another at the last entry read."""

    def write(db: Any) -> None:
        for at, kind in enumerate(writes):
            db["other" if kind == "o" else "c"].insert_one({"_id": f"{at}{kind}"})

    match = {"$match": {"documentKey._id": {"$regex": "m"}}}
    for first in (size, 0):
        _compare(rust_mongo, mongod_rs, write, match, first=first, more=size)


@pytest.mark.parametrize("more", [None, 1, 2])
@pytest.mark.parametrize("first", [None, 0, 1, 2, 4, 5, 6])
def test_the_events_before_a_drop_are_all_sent(
    rust_mongo: Any, mongod_rs: Any, first: int | None, more: int | None
) -> None:
    """Three inserts, the drop and the invalidate, however they are batched:
    those a small first batch left over were lost."""

    def write(db: Any) -> None:
        _insert(1, 1, 1)(db)
        db.drop_collection("c")

    seen = _compare(rust_mongo, mongod_rs, write, first=first, more=more)
    assert sum(len(batch[0]) for batch in seen) == 5


def test_large_events_are_counted(rust_mongo: Any, mongod_rs: Any) -> None:
    def counts(client: Any) -> dict:
        return client.admin.command("serverStatus")["metrics"]["changeStreams"]

    before = [counts(c) for c in (rust_mongo, mongod_rs)]
    _compare(rust_mongo, mongod_rs, _large_update, options=BOTH)
    _compare(rust_mongo, mongod_rs, _large_update, SPLIT, options=BOTH)
    after = [counts(c) for c in (rust_mongo, mongod_rs)]
    moved = [{k: int(a[k]) - int(b[k]) for k in a} for a, b in zip(after, before, strict=True)]
    same(*moved)
    assert moved[0]["largeEventsSplit"] == moved[0]["largeEventsFailed"] == 1


TOO_LONG = {"$concat": ["$a"] * 17}


@pytest.mark.parametrize(
    "expression",
    [
        {"$strLenBytes": TOO_LONG},
        {"$eq": [TOO_LONG, "q"]},
        {"$concat": ["$a"] * 17 + ["$none"]},
        {"$strLenBytes": {"$replaceAll": {"input": "$a", "find": "x", "replacement": "z" * 17}}},
        {
            "$strLenBytes": {
                "$replaceOne": {
                    "input": {"$concat": ["$a"] * 16},
                    "find": "x",
                    "replacement": "$a",
                }
            }
        },
        {"$strLenBytes": {"$concat": ["$a"] * 16 + [{"$literal": "z" * 777_215}]}},
        {"$strLenBytes": {"$concat": ["$a"] * 16 + [{"$literal": "z" * 777_216}]}},
    ],
    ids=["concat", "unused", "null", "replaceAll", "replaceOne", "largest", "one more"],
)
def test_no_string_reaches_16_mb(rust_mongo: Any, mongod_rs: Any, expression: dict) -> None:
    def run(client: Any, go: Callable[[Any], Any]) -> Any:
        db = client[DB]
        db.drop_collection("s")
        db.s.insert_one({"_id": 1, "a": "x" * MB})
        try:
            return go(db)
        except OperationFailure as e:
            return _error(e)

    for go in (
        lambda db: list(db.s.aggregate([{"$project": {"l": expression}}])),
        lambda db: db.s.count_documents({"$expr": expression}),
        lambda db: db.s.update_one({}, [{"$set": {"l": expression}}]).modified_count,
    ):
        same(run(rust_mongo, go), run(mongod_rs, go))
