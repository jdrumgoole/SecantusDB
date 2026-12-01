### Connections whose client has already left can be discarded

`secantusd-mdb` takes mongod 8.2.11's
`pessimisticConnectivityCheckForAcceptedConnections`, off by default and
settable at startup and at runtime.

#### Added

- With it on, the Linux server discards a connection whose client left
  before it was accepted, whether or not the client sent bytes first. Each
  is counted in `connsDiscardedDueToClientDisconnect` in FTDC's
  `transportLayerStats`, and gets no connection id and no log line. As on
  macOS mongod, the macOS server has the parameter and discards none.

#### Fixed

- `getParameter` / `setParameter` of it answered 72.

Fixes RM-690, in part (tests/backlog/test_rm_219_diag_query_settings.py::test_the_pessimistic_check_discards_departed_clients)
