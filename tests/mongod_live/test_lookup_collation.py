"""A `$lookup` under a collation, explained as SBE runs it (RM-839).

mongod 8.2 explains a `$lookup` under the command's `collation`, or over a
local collection with a default one, as SBE: the collator is a constant of
the plan's environment (`Collator({...}) (collator)`, in the slot after the
scan's), the local keys are a `collArrayToSet` under it, and the join is an
`IndexedLoopJoin` over an index whose collation is the query's (its seeks
made with `collKs`) or else a `HashJoin` whose key sets are a
`collAddToSet` (merged by `aggCollSetUnion`) and whose `hash_lookup` names
the collator. A foreign collection with a default collation under a plain
query is a plain hash join: its indexes carry its collation. Compared are
the whole `queryPlanner`, `executionStats` and classic `stages` of every
reply, less the clock and with each collection's UUID named by the
collection, at each verbosity, against a mongod whose time-based plan
yielding is off. Measured on 8.2.11, 2026-11-29.
"""

from __future__ import annotations

from typing import Any

import pytest
from bson import json_util

from tests.mongod_live.conftest import same
from tests.mongod_live.test_lookup_indexed_loop_join import _B, _FOREIGN, _LOCAL, _join, _normal

_DB = "lookup_collation"
_EN = {"collation": {"locale": "en", "strength": 2}}
_STRINGS_LOCAL = [{"_id": 1, "a": "X"}, {"_id": 2, "a": ["y", "Z"]}, {"_id": 3}]
_STRINGS_FOREIGN = [{"_id": 1, "b": "x"}, {"_id": 2, "b": "z"}, {"_id": 3, "b": "Y"}]

#: name -> (local documents, foreign documents, foreign indexes as (key,
#: options), command options, which collection has a default collation)
CASES: dict[str, tuple[list, list, list, dict, str | None]] = {
    "command_collation_over_a_collated_index": (_LOCAL, _FOREIGN, [(_B, _EN)], _EN, None),
    "command_collation_over_a_plain_index": (_LOCAL, _FOREIGN, [(_B, {})], _EN, None),
    "command_collation_without_an_index": (_LOCAL, _FOREIGN, [], _EN, None),
    "command_collation_over_strings": (
        _STRINGS_LOCAL,
        _STRINGS_FOREIGN,
        [(_B, _EN)],
        _EN,
        None,
    ),
    "command_collation_hash_join_over_strings": (
        _STRINGS_LOCAL,
        _STRINGS_FOREIGN,
        [],
        _EN,
        None,
    ),
    "collated_local_collection": (_LOCAL, _FOREIGN, [(_B, {})], {}, "c"),
    "collated_local_collection_over_a_collated_index": (
        _STRINGS_LOCAL,
        _STRINGS_FOREIGN,
        [(_B, _EN)],
        {},
        "c",
    ),
    "collated_foreign_collection": (_LOCAL, _FOREIGN, [(_B, {})], {}, "d"),
    "collated_foreign_collection_without_an_index": (_LOCAL, _FOREIGN, [], {}, "d"),
}


def explained(client: Any, case: str, verbosity: str) -> str:
    local, foreign, indexes, options, collated = CASES[case]
    client.drop_database(_DB)
    db = client[_DB]
    if collated:
        db.create_collection(collated, **_EN)
    db.c.insert_many(local)
    db.d.insert_many(foreign)
    for key, index_options in indexes:
        db.d.create_index(key, **index_options)
    command = {"aggregate": "c", "pipeline": [_join()], "cursor": {}, **options}
    reply = db.command("explain", command, verbosity=verbosity)
    names = {
        str(c["info"]["uuid"].as_uuid()): c["name"]
        for c in db.command("listCollections")["cursor"]["firstBatch"]
    }
    kept = {
        k: reply[k]
        for k in ("explainVersion", "queryPlanner", "executionStats", "stages")
        if k in reply
    }
    return json_util.dumps(_normal(kept, names), sort_keys=True)


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize("case", list(CASES))
def test_a_lookup_under_a_collation_is_explained_as_mongod_does(
    rust_mongo: Any, mongod_rs_no_yield: Any, case: str, verbosity: str
) -> None:
    same(explained(rust_mongo, case, verbosity), explained(mongod_rs_no_yield, case, verbosity))
