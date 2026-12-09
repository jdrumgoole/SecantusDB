### Rust MongoDB server: a new connection is accepted the moment it arrives

The accept loop slept 5 ms (about 7 ms on macOS) whenever no listener had a
connection, so every new connection waited for the next poll before its first
reply: 7.4 ms against mongod's 0.3 ms. It now waits in `poll` on the
listeners' descriptors, as mongod waits in its accept, and wakes for
housekeeping and for `stop`.

#### Fixed

- A connection's first reply no longer waits for the listener's next poll.
  Fixes RM-960 (tests/backlog/test_rm_1091_960.py::test_a_new_connection_is_accepted_without_waiting_for_a_poll)
