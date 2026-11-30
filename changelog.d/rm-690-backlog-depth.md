### FTDC reports the listener's backlog depth on Linux

`secantusd-mdb` on Linux now fills in `listenerSocketBacklogQueueDepths` in
FTDC's `transportLayerStats` as mongod 8.2.11 does. It always said 0.

#### Added

- With test commands enabled, `configureFailPoint` honours
  `asioTransportLayerHangBeforeAcceptCallback` and
  `asioTransportLayerHangDuringAcceptCallback`, which hold the listener
  before an accept starts and once it has a connection. Expired
  transactions and sessions are still reaped while it is held.

#### Fixed

- The depth is how many connections were queued when the last accept
  started, the one it then took included. It is 0 again once the queue has
  drained. On macOS it stays 0, as on mongod.

Fixes part of RM-690
(tests/backlog/test_rm_219_diag_query_settings.py::test_the_backlog_depth_is_measured_as_each_accept_starts).
