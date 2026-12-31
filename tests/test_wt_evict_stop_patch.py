"""`cmake/patch_wt_evict_stop.py` -- the WiredTiger patch that tells eviction
threads to end before it wakes one of them.

The script must apply to the vendored source as it is today, be a no-op the
second time, and refuse to write a file it could only half patch. The patched
function itself is run here over a stub of WiredTiger: when a thread is woken,
the server flag and every thread's run flag are already clear.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parent.parent
SCRIPT = REPO / "cmake" / "patch_wt_evict_stop.py"
SOURCE = REPO / "vendor" / "wiredtiger" / "src" / "evict" / "evict_lru.c"
MARKER = "/* secantus-patch: the threads are told to end before any is woken */"

STUB = r"""
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#define F_CLR(p, m) ((p)->flags &= ~(uint32_t)(m))
#define FLD_CLR(f, m) ((f) &= ~(uint32_t)(m))
#define WT_RET(a) do { int r_ = (a); if (r_ != 0) return (r_); } while (0)
#define WT_FULL_BARRIER() __sync_synchronize()
#define WT_CONN_SERVER_EVICTION 0x020u
#define WT_THREAD_ACTIVE 1u
#define WT_THREAD_RUN 2u
#define __wt_atomic_loadbool(p) (*(p))
#define __wt_atomic_storebool(p, v) (*(p) = (v))
#define __wt_verbose_info(...) ((void)0)
#define S2C(s) ((s)->conn)
typedef struct { uint32_t flags; } WT_THREAD;
typedef struct { int lock; uint32_t alloc; WT_THREAD **threads; } WT_THREAD_GROUP;
typedef struct {
    bool evict_server_running; uint32_t server_flags; WT_THREAD_GROUP evict_threads;
} WT_CONNECTION_IMPL;
typedef struct { WT_CONNECTION_IMPL *conn; } WT_SESSION_IMPL;
static uint32_t seen = 99;
static int woken, destroyed;
static void __wt_writelock(WT_SESSION_IMPL *s, int *l) { (void)s; *l = 1; }
static void look(WT_SESSION_IMPL *s)
{
    WT_THREAD_GROUP *g = &s->conn->evict_threads;
    seen = s->conn->server_flags | (uint32_t)s->conn->evict_server_running;
    if (!g->lock) seen |= 1u << 30;
    for (uint32_t i = 0; i < g->alloc; i++)
        if (g->threads[i] != NULL) seen |= (g->threads[i]->flags & WT_THREAD_RUN);
}
static void __wt_evict_server_wake(WT_SESSION_IMPL *s) { look(s); ++woken; }
static int __wt_thread_group_destroy(WT_SESSION_IMPL *s, WT_THREAD_GROUP *g)
{ (void)s; (void)g; ++destroyed; return (0); }
"""

DRIVER = r"""
int main(void)
{
    WT_THREAD t[3] = {{3}, {3}, {2}};
    WT_THREAD *all[5] = {&t[0], &t[1], NULL, &t[2], NULL};
    WT_CONNECTION_IMPL conn = {true, WT_CONN_SERVER_EVICTION, {0, 5, all}};
    WT_SESSION_IMPL session = {&conn};
    if (__wt_evict_threads_destroy(&session) != 0) return (1);
    printf("%u %d %d %u\n", seen, woken, destroyed, t[0].flags);
    /* Not running: nothing to stop. */
    if (__wt_evict_threads_destroy(&session) != 0) return (1);
    printf("%d %d\n", woken, destroyed);
    return (0);
}
"""


def _run(target: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), str(target)], capture_output=True, text=True, check=False
    )


@pytest.fixture
def source(tmp_path: Path) -> Path:
    if not SOURCE.exists():
        pytest.fail("vendor/wiredtiger is not checked out; the patch cannot be checked")
    target = tmp_path / "evict_lru.c"
    shutil.copy(SOURCE, target)
    return target


def test_patch_applies_to_the_vendored_source_and_is_idempotent(source: Path) -> None:
    assert MARKER not in source.read_text()
    first = _run(source)
    assert first.returncode == 0, first.stderr
    patched = source.read_text()
    assert patched.count(MARKER) == 1
    second = _run(source)
    assert second.returncode == 0 and "already patched" in second.stdout
    assert source.read_text() == patched


def test_patch_refuses_a_source_it_does_not_know(source: Path) -> None:
    text = source.read_text().replace(
        "__wt_atomic_storebool(&conn->evict_server_running, false);", "other();"
    )
    source.write_text(text)
    refused = _run(source)
    assert refused.returncode == 1 and "anchor found 0 times" in refused.stderr
    assert source.read_text() == text


@pytest.mark.skipif(
    sys.platform == "win32" or shutil.which("cc") is None, reason="needs a POSIX C compiler"
)
def test_no_thread_is_woken_while_one_may_still_run(source: Path) -> None:
    assert _run(source).returncode == 0
    text = source.read_text()
    start = text.index("int\n__wt_evict_threads_destroy(")
    function = text[start : text.index("\n}\n", start) + 3]
    here = source.parent
    (here / "run.c").write_text(STUB + function + DRIVER)
    made = subprocess.run(
        ["cc", "-Wall", "-Werror", str(here / "run.c"), "-o", str(here / "run")],
        capture_output=True,
        text=True,
        check=False,
    )
    assert made.returncode == 0, made.stderr
    ran = subprocess.run([str(here / "run")], capture_output=True, text=True, check=False)
    assert ran.returncode == 0, ran.stderr
    assert ran.stdout.splitlines() == ["0 1 1 1", "1 1"]
