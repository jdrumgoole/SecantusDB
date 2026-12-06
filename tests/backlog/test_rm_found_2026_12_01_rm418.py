"""What working RM-418 found, measured on mongod 8.2.11 (a one-member
replica set, 2026-12-01)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.mongod_reference import sort_type_lists


def _out_and_merge(client: Any) -> Any:
    source = client["rmfound418"].src
    source.drop()
    source.insert_one({"_id": 1})
    target = {"db": "config", "coll": "rmfound418"}
    try:
        return [
            mongo_answer(lambda stage=stage: list(source.aggregate([stage])))
            for stage in ({"$out": target}, {"$merge": {"into": target}})
        ]
    finally:
        client.config.drop_collection("rmfound418")


@pytest.mark.backlog_fixed("RM-1075")
def test_out_and_merge_into_config_are_refused(rust_mongo: Any, mongod_rs: Any) -> None:
    """`$out` and `$merge` into `config` were run; they are refused as on mongod."""
    expected = _out_and_merge(mongod_rs)
    assert [e[:2] for e in expected] == [("err", 31321), ("err", 31320)], expected
    assert _out_and_merge(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-1076")
def test_drop_database_config_in_a_session_is_refused(rust_mongo: Any, mongod_rs: Any) -> None:
    expected = mongo_answer(lambda: mongod_rs.drop_database("config"))
    assert expected[:2] == ("err", 40528), expected
    assert mongo_answer(lambda: rust_mongo.drop_database("config")) == expected


def _type_lists_sorted(answers: list[Any]) -> list[Any]:
    return [(*a[:2], sort_type_lists(a[2])) if a[0] == "err" else a for a in answers]


def _invalid_parameter_writes(client: Any) -> Any:
    params = client.config.clusterParameters
    client.admin.command({"setClusterParameter": {"defaultMaxTimeMS": {"readOperations": 7}}})

    def update(fields: dict[str, Any]) -> Any:
        return mongo_answer(
            lambda: params.update_one({"_id": "defaultMaxTimeMS"}, {"$set": fields}).modified_count
        )

    try:
        return [
            update({"readOperations": "x"}),
            update({"readOperations": -4}),
            update({"readOperations": 9, "zz": 1}),
            mongo_answer(lambda: params.insert_one({"_id": "nope"}).inserted_id),
            mongo_answer(lambda: params.insert_one({"_id": 5}).inserted_id),
        ]
    finally:
        params.delete_many({})


@pytest.mark.backlog_fixed("RM-1077")
def test_a_direct_write_of_an_invalid_parameter_is_refused(rust_mongo: Any, mongod_rs: Any) -> None:
    """An invalid direct write to `config.clusterParameters` was kept; it is
    refused before it commits, as mongod's op observer refuses it."""
    expected = _invalid_parameter_writes(mongod_rs)
    assert [e[:2] for e in expected] == [
        ("err", 14),
        ("err", 2),
        ("err", 40415),
        ("err", 96),
        ("err", 96),
    ], expected
    # A type list's order moves between mongod builds (Linux and macOS
    # 8.2.11 differ here), so it is compared as a set (RM-465).
    assert _type_lists_sorted(_invalid_parameter_writes(rust_mongo)) == _type_lists_sorted(expected)


def _other_parameter_writes(client: Any) -> Any:
    params = client.config.clusterParameters
    client.admin.command({"setClusterParameter": {"defaultMaxTimeMS": {"readOperations": 7}}})
    client.admin.command(
        {
            "setClusterParameter": {
                "changeStreamOptions": {"preAndPostImages": {"expireAfterSeconds": 5}}
            }
        }
    )

    def update(name: str, fields: dict[str, Any]) -> Any:
        return mongo_answer(
            lambda: params.update_one({"_id": name}, {"$set": fields}).modified_count
        )

    try:
        return [
            update("defaultMaxTimeMS", {"readOperations": 9}),
            update("changeStreamOptions", {"preAndPostImages": {"expireAfterSeconds": "x"}}),
            update("changeStreamOptions", {"preAndPostImages": {"expireAfterSeconds": 9}}),
            mongo_answer(
                lambda: (
                    params.insert_one(
                        {"_id": "changeStreams", "expireAfterSeconds": 60}
                    ).inserted_id
                )
            ),
            mongo_answer(lambda: params.delete_one({"_id": "changeStreams"}).deleted_count),
        ]
    finally:
        params.delete_many({})


@pytest.mark.backlog_fixed("RM-1077")
def test_a_direct_write_of_a_valid_parameter_is_kept(rust_mongo: Any, mongod_rs: Any) -> None:
    """A valid direct write commits, an invalid `changeStreamOptions` is
    refused by its own parser, and a delete is never checked."""
    assert _other_parameter_writes(rust_mongo) == _other_parameter_writes(mongod_rs)
