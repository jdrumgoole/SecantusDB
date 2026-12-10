### The oplog has no age limit, a PITR archive proves its chain, and a malformed query setting aborts as on mongod

Four decisions that bring the Rust MongoDB server closer to mongod 8.2.11.

The oplog is now held to its size alone, as mongod holds it, and to
`--oplogMinRetentionHours` (mongod's flag, default 0, off). The
`--oplog-retention-seconds` option, which truncated entries older than an hour
whatever the size, is gone, with `[oplog] retention_seconds`; its replacement
in `secantusd.toml` is `[oplog] min_retention_hours`.

#### Changed

- An oplog under its size loses nothing to age, however idle the store (RM-738,
  `tests/backlog/test_rm_738_no_oplog_age_limit.py`). The retired option is
  refused as an unknown argument, and a `retention_seconds` key as an unknown
  key.
- A PITR archive's segments overlap by one entry, as mongod's oplog fetcher
  chains its batches: each begins with the entry the last one ended at, and the
  server keeps the newest archived entry in its oplog for it. A restore across
  an oplog truncated while the archive was off is refused, naming the position
  after which the archive has a gap, instead of replaying without the missing
  entries (RM-737, `tests/backlog/test_rm_737_archive_gap.py`). Segment files
  are named `oplog-<start>-<end>.seg`.

#### Fixed

- A direct write that leaves the `querySettings` document of
  `config.clusterParameters` unparsable aborts the server exactly as mongod
  does: two fatal log lines (id 6384300) carrying the exception's text, then
  SIGABRT, with the write rolled back (RM-1078,
  `tests/backlog/test_rm_1078_query_settings_abort.py`).

Fixes RM-738 (tests/backlog/test_rm_738_no_oplog_age_limit.py::test_an_old_oplog_entry_is_kept_while_the_oplog_is_under_its_size), RM-737 (tests/backlog/test_rm_737_archive_gap.py::test_a_restore_across_a_truncation_is_refused), RM-1078 (tests/backlog/test_rm_1078_query_settings_abort.py::test_a_malformed_query_settings_document_aborts_the_server)
