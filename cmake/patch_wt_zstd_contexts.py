"""Idempotent patch: WiredTiger makes a zstd context when one is first wanted.

The built-in zstd compressor keeps a pool of 50 compression and 50
decompression contexts and makes them all as a connection opens. A
decompression context alone is 95 KB of memory asked for and several pages of
it written, and a server uses as many as it has threads compressing at once:
none, for a store with no zstd table. Measured 2026-12-31 on a cloud wake
(crates/secantus-cloud): 2.7 ms of each ``wiredtiger_open``, and over a
megabyte of every database awake.

What the patch changes in ``ext/compressors/zstd/zstd_compress.c``: the pool
starts with 50 empty places, and the thread that takes one makes its context.
The pool gives out the place returned last, so no more are made than were in
use at once.

What it does NOT change: the pool's size, what is compressed and how, and
what happens with no context to be had, which is zstd's own one-shot call.

Reapplying is a no-op: the marker comment is detected.
"""

from __future__ import annotations

import sys
from pathlib import Path

PATCH_MARKER = "/* secantus-patch: a zstd context is made when first wanted */"

GET_ANCHOR = """    wt_api->spin_unlock(wt_api, session, &(ctx_pool->list_lock));
    (*contextp)->next = NULL;

    return;
}
"""
GET = f"""    wt_api->spin_unlock(wt_api, session, &(ctx_pool->list_lock));
    (*contextp)->next = NULL;

    {PATCH_MARKER}
    if ((*contextp)->ctx == NULL) {{
        if (ctx_type == CONTEXT_TYPE_COMPRESS)
            (*contextp)->ctx = (void *)ZSTD_createCCtx();
        else
            (*contextp)->ctx = (void *)ZSTD_createDCtx();
        if ((*contextp)->ctx == NULL) {{
            /* No memory for one: the place goes back, and the caller does without. */
            wt_api->spin_lock(wt_api, session, &(ctx_pool->list_lock));
            (*contextp)->next = ctx_pool->free_ctx_list;
            ctx_pool->free_ctx_list = *contextp;
            wt_api->spin_unlock(wt_api, session, &(ctx_pool->list_lock));
            *contextp = NULL;
        }}
    }}

    return;
}}
"""

INIT_ANCHOR = """        if (ctx_type == CONTEXT_TYPE_COMPRESS)
            context->ctx = (void *)ZSTD_createCCtx();
        else
            context->ctx = (void *)ZSTD_createDCtx();

        if (context->ctx == NULL) {
            (void)wt_api->err_printf(
              wt_api, NULL, "zstd_init_context_pool: context create failure");
            return (errno);
        }
"""
# The parameter stays, for the callers; `calloc` made the context NULL.
INIT = """        (void)ctx_type;
"""

EDITS = ((GET_ANCHOR, GET), (INIT_ANCHOR, INIT))


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <path-to-zstd_compress.c>", file=sys.stderr)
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
    print(f"patched the zstd context pool in {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
