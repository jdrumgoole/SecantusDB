### A server killed just after it starts listening no longer leaves a store it cannot reopen

`secantusd-mdb` opens its spill engine (`<dbpath>/_tmp/spilldb`) right after
it starts listening. A `SIGKILL` that landed while WiredTiger was creating that
database left a half-written `WiredTiger.turtle.set` and no turtle; the next
start renamed the torn file into place and WiredTiger panicked
(`WiredTiger.turtle: fatal turtle file read error ... reached EOF`, exit by
`SIGABRT`), so the store would not open until `_tmp` was removed by hand.

#### Fixed

- A spill database with no `WiredTiger.turtle` is removed and created again
  when the server starts. `mongod` 8.2.11 empties `_tmp`, `spilldb` included,
  at every start (measured 2026-12-15). Found by
  `tests/backlog/test_rm_690_unix_socket.py::test_a_killed_servers_socket_is_bound_over`,
  which failed about 1 run in 30 under load; its failure message now keeps the
  server's whole log and the store's state at the kill.
