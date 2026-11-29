"""Found 2026-11-29 working RM-830: the memory a blocking stage reports for
documents a `$replaceRoot` built around `$$ROOT`."""

from __future__ import annotations

from typing import Any

import pytest

WRAP = {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}}

PIPELINES = {
    "sort": [WRAP, {"$sort": {"docs.x": 1}}],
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


@pytest.mark.backlog("RM-893")
def test_a_wrapped_root_is_sized_as_mongod_sizes_it(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 sizes a document `{docs: "$$ROOT"}` made at about
    twice what this server does: a `$sort` after it reports
    `totalDataSizeSortedBytesEstimate` 2220 (this server 864), and a
    `$_internalSetWindowFields` after a `$sort` and the wrap
    `maxTotalMemoryUsageBytes` 2152 (this server 1158; the `$sort` 5472
    against 2490). Without the wrap the two agree (1136, and 1566 after an
    `$addFields`)."""
    assert _figures(rust_mongo) == _figures(mongod)
