### A COPY FROM STDIN sent in the extended protocol is answered

`secantusd-pg` never answered the Sync that follows an extended-protocol
`COPY ... FROM STDIN` (libpq's `PQsendQueryParams`, tokio-postgres, any
driver that sends a COPY as Parse / Bind / Execute): the rows were stored
and the client waited for a `ReadyForQuery` that did not come. psycopg sends
a COPY in the simple protocol, which is why its suite never met it. Found
while forcing the interleavings of RP-268, a COPY between two connections
that failed `40001` once on a Windows CI runner, which is closed here.

#### Fixed

- `secantus-pgwire`: after the `CopyDone` (or `CopyFail`) of a COPY started
  by an extended-protocol Execute, the connection goes back to reading
  extended-protocol messages, so the client's Sync gets its
  `ReadyForQuery`. It stayed in the COPY state, where a Sync is ignored.
- `secantusd-pg`: a COPY the client ends with `CopyFail` reports where it
  stopped, as PostgreSQL 15.20 does: `CONTEXT: COPY t, line 3`.
- RP-268 is closed under the plan's decision D2 (b). Two tests force what
  its entry suspected, through the storage's test hook
  (`crates/secantus-pg/tests/embedded.rs`): the two transactions of
  psycopg's `test_copy_table_across` write no row in common, and no
  statement of either fails with any row write of the other held, or with
  the other's block held half-way through its move to a new snapshot (496
  scenarios). The Windows lane runs them (`psycopg-windows.yml`).
  Fixes RP-268
  (`tests/backlog/test_rp_copy_extended.py::test_an_extended_protocol_copy_in_is_answered_at_its_sync`).

#### Added

- `secantusd-pg`: with `SECANTUS_PG_CONFLICT_LOG` set in its environment,
  the server writes the row and the storage's cause of every write conflict
  it answers `40001` to its log. The psycopg gauge sets it, so a `40001`
  that cannot be reproduced leaves its cause in the run's artifact.
