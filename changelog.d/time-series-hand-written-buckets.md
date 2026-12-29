### Hand-written time-series buckets cannot exhaust the server

A client may write to `system.buckets.<name>` directly, so what a bucket holds
is what a client put there. The Rust MongoDB server decoded a bucket's whole
compressed column before reading any of it: a column of a few kilobytes could
stand for enough values to take all the memory there was, an uncompressed
bucket with one large row number did the same, and a column nested deeply
enough ended the process. An update could also leave any shape at all among
the buckets, which only an insert was checked for.

A bucket is now read one measurement at a time, as mongod reads it. A
compressed column's layout is checked in every message on any collection, and
every write to the buckets is held to their validator, with mongod 8.2.11's
codes and messages.

Reads by date are also right at the edges of what a bucket's `_id` can hold: a
`$gt` before 1970 or a `$lt` after 2106 returned nothing where mongod returns
the measurements.

#### Fixed

- A compressed column that is not laid out as one is refused with 378
  (`NonConformantBSON`) before the command runs, naming the element and the
  document's `_id`.
- Columns are decoded as they are read, with a reference object at most 200
  deep; a bucket larger than a batch is streamed. (`secantus-core`'s
  `bsoncolumn::Values`.)
- `update`, replacement, pipeline and upsert writes and `findAndModify` on
  `system.buckets.*` are validated (121); a write that bypasses validation
  still needs the `control.min` time a bucket is keyed by (6781400 to
  6781402).
- Reading a malformed bucket gives mongod's error rather than an empty or
  partial result, and an insert reopens, compresses or leaves alone a
  hand-written bucket as mongod does.
- Time-series predicates on dates before 1970, past 2038 and past 2106 select
  the right buckets; one whose bucket span is past the first or last date is
  refused with 159 (`DurationOverflow`).

Tests: `tests/mongod_live/test_time_series_hand_written_buckets.py`.
