### Date `$densify`, calendar-unit range windows, the live oplog and `restore` from an unopened backup

A review of the documentation against the running servers found four places
where the Rust MongoDB server gave a different answer from mongod 8.2.11.
`$densify` with a `unit` and a `$setWindowFields` range window in months,
quarters or years were refused. Writes to `local.oplog.rs` were refused with
the wrong code, never returned (`findAndModify`), or went through
(`bulkWrite`, `createIndexes`, `drop`, `dropDatabase` on `local`).
`secantusd-mdb restore` refused a backup archive that had been extracted but
never opened.

#### Added

- `$densify` fills a date field: `range.unit` takes `millisecond`, `second`,
  `minute`, `hour`, `day`, `week`, `month`, `quarter` and `year`, with
  `bounds` of `"full"`, `"partition"` or two dates. Each value is the
  previous one plus `step` units, as on mongod, so a month step from 31
  October gives 30 November, 30 December, 30 January and 28 February
  (tests/mongod_live/test_densify_dates.py).
- A `$setWindowFields` window with `range` and a `unit` of `month`,
  `quarter` or `year`.

#### Fixed

- `$densify` names what it refuses as mongod does: an unknown unit (9), a
  `unit` that is not a string (14), a fractional step with a unit (6586400),
  numeric bounds with a unit (5733409), date bounds without one (5733410),
  bounds of two kinds or descending (5733402), a value of the other kind in
  a document (6053600) and a value that is neither a number nor a date
  (5733201). Numeric bounds that are equal are accepted.
- `insert`, `update`, `delete`, `findAndModify`, `bulkWrite` and
  `createIndexes` on `local.oplog.rs` answer 73 `cannot write to
  local.oplog.rs`; `drop` answers 5255000, and a rename onto it and
  `dropDatabase` on `local` answer 20
  (tests/mongod_live/test_oplog_writes.py). Before this, `bulkWrite`
  inserted into the oplog, `findAndModify` never returned, and the drops
  were acknowledged.
- `secantusd-mdb restore --source` reads a backup that was extracted from
  its archive and never opened (a directory holding `WiredTiger.backup` and
  no `WiredTiger.wt`). The change is in `secantus-storage`, which the
  PostgreSQL server links too.
- `--cache-size`'s help text states the default the server uses (mongod's:
  half of the memory left after the first 1 GB, at least 256M), not `4G`.
