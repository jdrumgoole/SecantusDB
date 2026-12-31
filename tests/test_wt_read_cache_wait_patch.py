"""`cmake/patch_wt_read_cache_wait.py` -- the WiredTiger patch that stops a read
outside a transaction waiting for other sessions' dirty content.

What the patched engine does is held by `crates/secantus-wt/tests/cache_wait.rs`
and, through the server, `tests/mongod_live/test_reads_under_cache_pressure.py`.
Here: the script applies to the vendored source as it is today, is a no-op the
second time, and refuses a file it does not know.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parent.parent
SCRIPT = REPO / "cmake" / "patch_wt_read_cache_wait.py"
SOURCE = REPO / "vendor" / "wiredtiger" / "src" / "include" / "cursor_inline.h"
MARKER = "/* secantus-patch: a bare read adds no dirty content */"


def _run(target: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), str(target)], capture_output=True, text=True, check=False
    )


@pytest.fixture
def header(tmp_path: Path) -> Path:
    if not SOURCE.exists():
        pytest.fail("vendor/wiredtiger is not checked out; the patch cannot be checked")
    target = tmp_path / "cursor_inline.h"
    shutil.copy(SOURCE, target)
    return target


def test_patch_applies_to_the_vendored_source_and_is_idempotent(header: Path) -> None:
    before = header.read_text()
    assert MARKER not in before
    first = _run(header)
    assert first.returncode == 0, first.stderr
    patched = header.read_text()
    assert patched.count(MARKER) == 1
    # One statement changes, and nothing else in the file.
    gone = [line for line in before.splitlines() if line not in patched.splitlines()]
    assert gone == [
        "          __wt_evict_app_assist_worker_check(session, false, false, true, NULL), "
        "WT_ROLLBACK);"
    ]
    second = _run(header)
    assert second.returncode == 0, second.stderr
    assert "already patched" in second.stdout
    assert header.read_text() == patched


def test_a_missing_anchor_leaves_the_file_untouched(header: Path) -> None:
    broken = header.read_text().replace("session->ncursors == 0)\n", "session->ncursors < 1)\n")
    header.write_text(broken)
    result = _run(header)
    assert result.returncode == 1
    assert "anchor found 0 times" in result.stderr
    assert header.read_text() == broken


def test_an_unknown_file_is_refused(tmp_path: Path) -> None:
    other = tmp_path / "txn_inline.h"
    other.write_text("int x;\n")
    assert _run(other).returncode == 1
    assert other.read_text() == "int x;\n"
