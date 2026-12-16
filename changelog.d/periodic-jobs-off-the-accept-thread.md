### The accept loop only accepts

The Rust MongoDB server ran its housekeeping, the transaction reaper and the
logical session cache's refresh and reap (which write to storage), on the
thread that accepts connections, so a slow storage write delayed every new
connection. mongod 8.2.11 runs each on its own `PeriodicRunner` job. The
server now does the same: `abortExpiredTransactions` (every
`transactionLifetimeLimitSeconds` / 2, between 1 and 60 seconds),
`LogicalSessionCacheRefresh` and `LogicalSessionCacheReap` (both every
`logicalSessionRefreshMillis`, neither started under
`disableLogicalSessionCacheRefresh`), each on a thread of its own. The
counts in `top`, `currentOp` and the session-cache statistics are unchanged.

#### Fixed

- The accept loop no longer runs the transaction reaper or the session
  cache jobs, which also no longer wait on a `hangBeforeAccept` failpoint.
- `tests/mongod_live/test_ingress_admission.py::test_the_connection_rate_limiter_is_reported`
  connects its three clients to the IP literal, released together, on both
  servers. A member named `localhost` made each connect try `::1` first, so
  the three did not arrive together (RM-008).
