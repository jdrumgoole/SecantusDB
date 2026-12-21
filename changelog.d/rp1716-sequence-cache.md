### The Rust PostgreSQL server hands out a sequence's CACHE

A sequence created with `CACHE n` now gives each session n values at a
time, as PostgreSQL's `nextval_internal` does: two sessions taking turns at
a `CACHE 5` sequence get 1, 6, 2, 7, not 1, 2, 3, 4.

#### Fixed

- `nextval` fetches `CACHE` values into the session's own table and hands
  them out with no read or write of the sequence. The session's own
  `setval` or `ALTER SEQUENCE`, and `DISCARD SEQUENCES`, throw its cached
  values away; a rewriting `ALTER SEQUENCE` or `TRUNCATE ... RESTART
  IDENTITY` (a new relfilenode) throws away every session's.
- An identity column's `CACHE` option (`GENERATED ... AS IDENTITY (CACHE
  4)`) reaches its sequence; it was dropped.

Fixes RP-1716 (tests/backlog/test_rp_found_rp1418.py::test_a_sequence_hands_out_its_cache,
tests/backlog/test_rp_found_rp1418.py::test_a_sequence_cache_is_dropped_as_postgresql_drops_it)
