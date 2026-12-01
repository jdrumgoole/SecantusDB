### The RM-690 test's own client no longer departs unaccepted

The test of `pessimisticConnectivityCheckForAcceptedConnections` counts the
clients Linux mongod discards for having left before it accepted them. The
client it opens after each round streamed its monitoring, and so opened a
round-trip monitor's connection in the background right after its first
`hello`; closing the client could leave that connection queued, and mongod
counted it as a fourth departed client (CI run 46641804322: `[4, 3]` for
`[3, 3]`). That client now polls, as the backlog-depth test's already does,
and opens no connection it does not use.

#### Fixed

- `tests/backlog/test_rm_219_diag_query_settings.py::test_the_pessimistic_check_discards_departed_clients`
  counts only the clients it sends away (RM-690).
