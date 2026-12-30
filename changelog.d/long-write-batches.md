### Long write batches no longer slow down as they grow

Every statement of an `update`, `delete` or `bulkWrite` is listed by
`currentOp` in place of its command while it runs. The Rust MongoDB server put
the command's own listing back after each statement by copying it, statements
and all, so the time a batch took grew with the square of its length: 8,000
updates in one `bulk_write` took 23 seconds.

#### Fixed

- The command's listing is put back without being copied.
  (`tests/mongod_live/test_long_write_batches.py`)
