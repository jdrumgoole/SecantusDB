### `top` counts the logical session cache's work on `config.system.sessions`

As mongod 8.2.11 does, `top` now lists `config.system.sessions` from the
start and counts what the logical session cache does to it: the `listIndexes`
both its jobs begin with (once as the process starts, and again at every
refresh and reap), the `createIndexes` while the collection is missing, an
update for each session used since the last refresh, a remove for each one
ended, a query when a cursor's session is looked up, and the reaper's read of
`config.transactions`. A standalone counts both jobs at its start, a replica-set
member the reaper's look.

#### Fixed

- A session whose only activity is an open cursor is no longer written to
  `config.system.sessions` by a refresh, as on mongod: its `lastUse` stood
  still across a refresh there (a cursor's session is looked up, not
  refreshed).

#### Added

- `top` counts the session cache's operations on `config.system.sessions`
  and `config.transactions`. Fixes part of RM-1082
  (tests/backlog/test_rm_040_split.py::test_top_lists_the_sessions_machinerys_collection,
  tests/backlog/test_rm_040_split.py::test_top_counts_the_session_caches_jobs,
  tests/mongod_live/test_top_sessions_startup.py).
