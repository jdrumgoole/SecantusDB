"""Idempotent patch: WiredTiger's eviction threads end when they are told to.

``__wt_evict_threads_destroy`` clears the server flag, wakes an eviction
thread, and only then does the thread group clear each thread's run flag,
signalling between one and the next. A thread that runs before its own flag is
cleared finds no server to be and no reason to pause (it pauses only while the
server flag is set), so it goes round ``__evict_thread_run`` until its flag
goes: and it does so on the processor the closing thread was about to clear it
on, for as long as the scheduler lets it. It happens twice a life, as recovery
ends and as the connection closes. Measured 2026-12-31 on a cloud wake
(crates/secantus-cloud) on four busy cores: 8.5 ms of processor time a wake,
in runs of up to 19 ms at a time.

What the patch changes in ``src/evict/evict_lru.c``: the threads' run flags
are cleared with the server flag, before any thread is woken.

What it does NOT change: the order in which a thread sees the two (the server
flag first), the lock both are cleared under, or what a thread does as it
ends. The thread group still clears the run flags, which by then are clear.

Reapplying is a no-op: the marker comment is detected.
"""

from __future__ import annotations

import sys
from pathlib import Path

PATCH_MARKER = "/* secantus-patch: the threads are told to end before any is woken */"

DECL_ANCHOR = """__wt_evict_threads_destroy(WT_SESSION_IMPL *session)
{
    WT_CONNECTION_IMPL *conn;

"""
DECL = """__wt_evict_threads_destroy(WT_SESSION_IMPL *session)
{
    WT_CONNECTION_IMPL *conn;
    uint32_t i;

"""

STOP_ANCHOR = """    __wt_atomic_storebool(&conn->evict_server_running, false);
    __wt_evict_server_wake(session);
"""
STOP = f"""    __wt_atomic_storebool(&conn->evict_server_running, false);
    {PATCH_MARKER}
    WT_FULL_BARRIER();
    for (i = 0; i < conn->evict_threads.alloc; ++i)
        if (conn->evict_threads.threads[i] != NULL)
            F_CLR(conn->evict_threads.threads[i], WT_THREAD_RUN);
    __wt_evict_server_wake(session);
"""

EDITS = ((DECL_ANCHOR, DECL), (STOP_ANCHOR, STOP))


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <path-to-evict_lru.c>", file=sys.stderr)
        return 2
    path = Path(sys.argv[1])
    text = path.read_text()
    if PATCH_MARKER in text:
        print(f"already patched: {path}")
        return 0
    # Every anchor must match exactly once BEFORE anything is written.
    for anchor, _ in EDITS:
        if text.count(anchor) != 1:
            print(
                f"error: anchor found {text.count(anchor)} times in {path}:\n{anchor}",
                file=sys.stderr,
            )
            return 1
    for anchor, replacement in EDITS:
        text = text.replace(anchor, replacement)
    tmp = path.with_name(path.name + ".secantus-tmp")
    tmp.write_text(text)
    tmp.replace(path)
    print(f"patched the stop of the eviction threads in {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
