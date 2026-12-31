"""Idempotent patch for WiredTiger's cursors: a read outside a transaction does
not wait for the cache's dirty content to be written out.

Targets ``src/include/cursor_inline.h``.

``__cursor_enter`` runs when a session positions its first cursor, and makes
the thread help with eviction when the cache is over a trigger. It asks as a
writer would, so the dirty trigger (20% of the cache) and the updates trigger
count as well as the cache being full. Inside a transaction that does no harm:
``begin_transaction`` has already asked, as a read, and a session with a
snapshot is only asked about a full cache. A read outside a transaction has
neither, so it waited for dirty content it did not make. While an open
transaction held more than the trigger, which cannot be written out before it
ends, every such read waited until WiredTiger rolled that transaction back,
about 89 seconds later.

mongod reads inside WiredTiger transactions and never waits there. This
storage engine reads outside them. Measured on 2026-12-31 with a 256 MB cache
and 70 MB held by one transaction: ``find``, ``count``, ``aggregate`` and
``listCollections`` answered in 0.01 s on mongod 8.2 and in 89 s here.

What the patch changes: ``__cursor_enter`` asks as a read when the session is
running neither a transaction nor a write of its own. ``WT_TXN_RUNNING`` and
``WT_TXN_AUTOCOMMIT`` are the two flags WiredTiger's own API macros use to
tell the two apart (``src/include/api.h``).

What it does NOT change:

- A read still waits when the cache is full (``eviction_trigger``, 95%).
- Writes, and everything inside a transaction, ask as before.
- Nothing on disk, and no durability or visibility rule.

Reapplying is a no-op: the marker comment is detected.
"""

from __future__ import annotations

import sys
from pathlib import Path

PATCH_MARKER = "/* secantus-patch: a bare read adds no dirty content */"

ANCHOR = """    if (session->ncursors == 0)
        WT_RET_ONLY(
          __wt_evict_app_assist_worker_check(session, false, false, true, NULL), WT_ROLLBACK);
    ++session->ncursors;
"""
REPLACEMENT = f"""    {PATCH_MARKER}
    if (session->ncursors == 0)
        WT_RET_ONLY(
          __wt_evict_app_assist_worker_check(session, false,
            !F_ISSET(session->txn, WT_TXN_AUTOCOMMIT | WT_TXN_RUNNING), true, NULL),
          WT_ROLLBACK);
    ++session->ncursors;
"""


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <path-to-cursor_inline.h>", file=sys.stderr)
        return 2
    path = Path(sys.argv[1])
    if path.name != "cursor_inline.h":
        print(f"error: no read cache wait edit for {path.name}", file=sys.stderr)
        return 1
    text = path.read_text()
    if PATCH_MARKER in text:
        print(f"already patched: {path}")
        return 0
    if text.count(ANCHOR) != 1:
        print(
            f"error: anchor found {text.count(ANCHOR)} times in {path}:\n{ANCHOR}",
            file=sys.stderr,
        )
        return 1
    tmp = path.with_name(path.name + ".secantus-tmp")
    tmp.write_text(text.replace(ANCHOR, REPLACEMENT))
    tmp.replace(path)
    print(f"patched the bare read's cache wait into {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
