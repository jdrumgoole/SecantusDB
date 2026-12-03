### An index intersection rechecks its own clauses first

The Rust MongoDB server's `explain` now lists the FETCH filter above an
`AND_SORTED` as mongod 8.2 does: the clauses its scans were assigned
first, then the rest.

#### Fixed

- `{$or: [{a: 1}, {b: 2}], e: 3, f: 4}` over indexes on all four fields
  rechecks `e`, `f`, then the `$or` above `AND_SORTED(e_1, f_1)`, as
  mongod 8.2.11 does; the `$or` came first before.

Fixes RM-988 (tests/backlog/test_rm_found_2026_12_01_rm851.py::test_an_intersection_rechecks_its_own_clauses_first)
