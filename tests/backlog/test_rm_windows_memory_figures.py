"""`explain`'s memory figures on Windows (RM-10036, found 2026-12-15 working
RM-10030).

mongod's memory accounting reads C++ object sizes, and its Windows build
(MSVC) answers otherwise than its Linux one; this server's figures are the
same on every platform (Linux's). Measured on mongod 8.2.11 for Windows
(Windows 11 build 26300): a `$sum` window function holds 208 bytes where
Linux's holds 176, and a document carrying a `$score` counts 8 bytes less.
`[{$score: {score: "$x"}}, {$_internalSetWindowFields: {sortBy: {x: -1},
output: {z: {$sum: "$x"}}}}]` over the six documents of `_stats`:
`maxTotalMemoryUsageBytes` 3442 on mongod for Windows, 3458 here (+32 for
the function, -8 a document). CI compares with Linux mongod only, so this
gap is checked on Windows alone.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import only_on


@pytest.mark.backlog("RM-10036")
def test_a_window_behind_a_score_counts_its_memory_as_mongod_does_on_windows(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 for Windows: the window holds 3442 bytes over six
    documents (13683 over 25); this server 3458 (13851)."""
    only_on("win32", why="mongod's Windows build sizes documents unlike its Linux one")
    from tests.backlog.test_rm_found_2026_12_14_rm830 import _stats

    window = {"$_internalSetWindowFields": {"sortBy": {"x": -1}, "output": {"z": {"$sum": "$x"}}}}
    pipeline = [{"$score": {"score": "$x"}}, window]
    for n in (6, 25):
        want = _stats(mongod, pipeline, n)
        assert want and _stats(rust_mongo, pipeline, n) == want
