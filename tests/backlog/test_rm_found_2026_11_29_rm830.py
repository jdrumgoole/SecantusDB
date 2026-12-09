"""Found 2026-11-29 working RM-830: the memory a blocking stage reports for
documents a `$replaceRoot` built around `$$ROOT`."""

from __future__ import annotations

from typing import Any

import pytest

WRAP = {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}}

# A `$sort` straight after the wrap counts it as mongod does since RM-893's
# first part (`aggregate::tests::a_sort_counts_the_root_a_wrapping_document_holds`).
PIPELINES = {
    "window": [
        {"$sort": {"x": 1}},
        WRAP,
        {"$setWindowFields": {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}},
    ],
}

FIGURES = ("totalDataSizeSortedBytesEstimate", "maxTotalMemoryUsageBytes")


def _figures(client: Any) -> dict:
    """Each pipeline's blocking stages and their memory figures, at
    `executionStats`, over six `{_id, x}` documents."""
    client.drop_database("rm830f")
    db = client.rm830f
    db.d.insert_many([{"_id": n, "x": n} for n in range(1, 7)])
    out = {}
    for name, pipeline in PIPELINES.items():
        reply = db.command(
            "explain",
            {"aggregate": "d", "pipeline": pipeline, "cursor": {}},
            verbosity="executionStats",
        )
        out[name] = [
            (next(iter(stage)), {k: stage[k] for k in FIGURES if k in stage})
            for stage in reply["stages"]
            if any(k in stage for k in FIGURES)
        ]
    return out


@pytest.mark.backlog_fixed("RM-893")
def test_a_wrapped_root_is_sized_as_mongod_sizes_it(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11: a `$_internalSetWindowFields` after a `$sort` and the
    wrap reports `maxTotalMemoryUsageBytes` 2152, and its own `$sort`
    `totalDataSizeSortedBytesEstimate` 5472; this server gave 1158 and 3846.
    The wrapped root holds the sort key the query layer attached to each
    document, because the `$rank` reads it."""
    assert _figures(rust_mongo) == _figures(mongod)
