### Idle cursors live as long as mongod's, and `serverStatus` reports more

A program that took more than ten minutes over one batch of a cursor lost the
cursor on the MongoDB server: its next `getMore` answered `CursorNotFound`.
`mongod` times out only cursors opened outside a session, and drivers open
theirs in one.

#### Fixed

- A cursor opened in a session is no longer closed for sitting idle; it goes
  when its session ends or expires. `noCursorTimeout` is honoured, and a
  tailable cursor outside a session follows `cursorTimeoutMillis` like any
  other (`tests/mongod_live/test_cursor_timeouts.py`).

#### Added

- `serverStatus` reports `repl`, `defaultRWConcern`,
  `featureCompatibilityVersion`, `readConcernCounters`, `opcountersRepl` and
  the whole of `metrics.cursor`: cursors opened, timed out, read past their
  first batch, how long they were open, and how many are pinned or were
  opened with `noCursorTimeout`
  (`tests/mongod_live/test_server_status_sections.py`).
