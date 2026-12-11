### Windows: a new connection is accepted the moment it arrives

On Windows the MongoDB server's accept loop slept 5 ms between looks at its
listeners, so every new connection waited about 5.4 ms before its first
reply. It now waits in `WSAPoll` on the listeners, woken by `stop` through a
loopback socket pair, as it waits in `poll` on Linux and macOS (RM-960).

#### Fixed

- **Windows: no 5 ms wait to accept a connection.** Connect to first reply,
  measured on Windows 11 (debug build, 300 connections): median 5.4 ms ->
  0.60 ms, p99 6.0 ms -> 0.79 ms; an idle server uses half the CPU it did.
  RM-960's regression test
  (`tests/backlog/test_rm_1091_960.py::test_a_new_connection_is_accepted_without_waiting_for_a_poll`)
  now runs in Windows CI, and connects to the IPv4 address both servers
  listen on: Windows tries `::1` for `localhost` first and spends about 2 s
  on the refusal, for mongod 8.2.11 as for this server.
