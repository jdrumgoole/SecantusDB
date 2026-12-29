"""`distinct` over more than its answer may hold.

mongod refuses a `distinct` twice over: as it reads, once the values it has
met come to 16 MB less 4 KB as the elements they were met in, their names
included (17217, under the executor's prefix), and as it writes the reply,
once the reply's message does (31299, as it is). Both are to the byte
(measured 8.2.11, 2026-12-29).
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from tests.mongod_live.conftest import mongo_answer

CAP = 16 * 1024 * 1024 - 4096
LENGTH = 100_000
MANY = 160


def _values() -> list[str]:
    return [f"{i:08}" + "x" * (LENGTH - 8) for i in range(MANY)]


def _under(key: str, value: Any) -> dict[str, Any]:
    for part in reversed(key.split(".")):
        value = {part: value}
    return value


def _last(name: int) -> int:
    """How long the last string is that the values as they are met have no
    room for, each a string under a name this long."""
    return CAP - sum(1 + name + 1 + 4 + LENGTH + 1 for _ in range(MANY)) - (1 + name + 1 + 4 + 1)


def _reply_last() -> int:
    """The same of the reply's message."""
    ahead = 16 + 4 + 1 + 4 + 8 + 5
    held = sum(1 + len(str(i)) + 1 + 4 + LENGTH + 1 for i in range(MANY))
    return CAP - ahead - held - (1 + len(str(MANY)) + 1 + 4 + 1)


def _digest(answer: Any) -> Any:
    if answer[0] != "ok":
        return answer
    return "ok", len(answer[1]), hash(tuple(map(str, answer[1])))


@pytest.mark.parametrize("over", [-1, 0])
@pytest.mark.parametrize("indexed", [False, True], ids=["documents", "index"])
@pytest.mark.parametrize(
    ("key", "size"),
    [("longfieldname", _last), ("a.longfieldname", _last), ("p", None)],
    ids=["name", "path", "reply"],
)
def test_a_distinct_is_refused_at_mongods_byte(
    rust_mongo: Any,
    mongod: Any,
    key: str,
    size: Callable[[int], int] | None,
    indexed: bool,
    over: int,
) -> None:
    length = size(len(key.rsplit(".")[-1])) if size else _reply_last()
    values = [*_values(), "z" * (length + over)]
    answers = []
    for client in (rust_mongo, mongod):
        coll = client.large_distinct.c
        coll.drop()
        if indexed:
            coll.create_index(key)
        coll.insert_many([{"_id": i, **_under(key, v)} for i, v in enumerate(values)])
        answers.append(_digest(mongo_answer(lambda coll=coll: coll.distinct(key))))
        coll.drop()
    ours, theirs = answers
    assert (theirs[0] == "ok") == (over < 0)
    assert ours == theirs


def test_the_elements_of_an_array_are_met_under_their_places(rust_mongo: Any, mongod: Any) -> None:
    answers = []
    for client in (rust_mongo, mongod):
        coll = client.large_distinct.c
        for extra in (_reply_last() - 1, _reply_last()):
            coll.drop()
            coll.insert_one({"_id": 0, "longfieldname": _values()})
            coll.insert_one({"_id": 1, "longfieldname": ["z" * extra]})
            answers.append(_digest(mongo_answer(lambda c=coll: c.distinct("longfieldname"))))
        coll.drop()
    assert [a[0] for a in answers[2:]] == ["ok", "err"]
    assert answers[:2] == answers[2:]


def test_a_value_met_again_takes_no_room(rust_mongo: Any, mongod: Any) -> None:
    """Read over 60 MB: 1, 1.0 and a string met in many documents are one."""
    answers = []
    for client in (rust_mongo, mongod):
        coll = client.large_distinct.c
        coll.drop()
        for at in range(0, 10_000, 1_000):
            coll.insert_many(
                [
                    {
                        "_id": i,
                        "v": [i % 70, float(i % 90), f"{i % 700:06}" + "w" * 5_000],
                        "n": {"q": i % 1_234 if i % 3 else None},
                    }
                    for i in range(at, at + 1_000)
                ]
            )
        client.large_distinct.command({"create": "v", "viewOn": "c", "pipeline": []})
        view = client.large_distinct.v
        grouped = lambda v=view: v.distinct("n.q")  # noqa: E731
        for read in (
            lambda c=coll: c.distinct("v"),
            lambda c=coll: c.distinct("n.q"),
            lambda c=coll: c.distinct("v", {"_id": {"$gte": 9_000}}),
            lambda c=coll: c.distinct("_id"),
            grouped,
        ):
            answer = mongo_answer(read)
            values = [repr(x) for x in answer[1]]
            # A view's come from a `$group`, in its hash table's order.
            answers.append((answer[0], values if read != grouped else sorted(values)))
        client.large_distinct.v.drop()
        coll.drop()
    assert answers[:5] == answers[5:]
