### `pg_stat_activity` shows each connection's client address and port

The Rust PostgreSQL server's `pg_stat_activity` now reports `client_addr`
and `client_port` for every client backend, the same values
`inet_client_addr()` and `inet_client_port()` answer on that connection, as
PostgreSQL does. They were NULL.

#### Fixed

- `pg_stat_activity.client_addr` and `client_port` carry the connection's
  address and port.

Fixes RP-1725 (tests/backlog/test_rp_found_rp1418.py::test_pg_stat_activity_shows_the_client)
