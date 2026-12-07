### A clustered `_id` range returns what its bounds decide

The Rust MongoDB server rechecked an `_id` comparison that a clustered
collection's scan bounds had already decided, so its reads lost rows that
mongod 8.2.11 returns.

#### Fixed

- A ranged clustered scan now matches only its residual filter, as mongod's
  `CLUSTERED_IXSCAN` does: `{_id: {$gt: NaN}}` returns the numbers above
  NaN, `{_id: {$lt: 3}}` a stored NaN, and `{_id: {$gt: "a"}}` the `{}` that
  ends the string range, in `find`, `count`, `aggregate` and `delete` alike.
  Fixes RM-948 (tests/backlog/test_rm_clustered_explain.py::test_a_read_returns_what_its_id_bounds_decide)
