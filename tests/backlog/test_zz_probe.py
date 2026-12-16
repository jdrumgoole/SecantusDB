"""scratch probe (never committed)"""
from __future__ import annotations
import json, os
from typing import Any
import pytest
from tests.backlog.opdebug import logged, no_timed_yields_on
from tests.backlog.test_rm_355_364 import _many_series, _both, _counts

KEYS = ("keysExamined","docsExamined","hasSortStage","numYields","nreturned","cursorExhausted","nBatches","planSummary","queryFramework")
PIPES = json.loads(os.environ.get("PROBE_PIPES", "[]"))

@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("pipeline", PIPES, ids=str)
def test_probe(rust_mongo: Any, mongod_rs: Any, pipeline: list) -> None:
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline, **({'batchSize': int(os.environ['PROBE_BATCH'])} if os.environ.get('PROBE_BATCH') else {}))), _many_series)
    out = {}
    for s, (lines, _) in got.items():
        out[s] = [{k: a.get(k) for k in KEYS if k in a} for _, a in lines]
    print("\nPROBE", json.dumps(pipeline), "\n  mongod", out["mongod"], "\n  rust  ", out["rust"])
