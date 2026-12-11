### `compact` of a non-logged standalone gives back everything that was deleted

A standalone store whose data tables are non-logged and timestamped
(`SECANTUS_DATA_NONLOGGED=1`) kept the space of deleted records behind the
oldest timestamp, five minutes behind the clock, so `compact` and
`autoCompact` of a collection three quarters deleted gave back about half
of it, where a standalone `mongod` 8.2.11 gives back all (`bytesFreed`
40,972,288 of 45,101,056). A standalone has no reader at an older time, so
both now move the oldest timestamp up to the newest committed entry first.
A replica-set member keeps the window, as `mongod` as one does (measured:
the same `bytesFreed`, 33,333,248, from both). The change is in
`secantus-storage`, which the PostgreSQL server links too; it reaches only a
timestamped standalone store.

#### Fixed

- Fixes RM-10002 (`crates/secantus-storage/tests/compact.rs::a_nonlogged_standalone_compacts_what_it_deleted_at_once`).
- `compact_gives_a_collections_free_space_back` failed 37 of 40 runs in the
  non-logged mode: its baseline size was taken before WiredTiger's first
  compaction checkpoint, which is forced and trims a few pages off a file
  whether or not it compacts anything. The baseline is now taken after one.
