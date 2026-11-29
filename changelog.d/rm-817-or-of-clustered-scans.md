### An `$or` of `_id` ranges on a clustered collection reads each range

The Rust MongoDB server now plans each branch of a rooted `$or` over a
clustered collection's key as mongod 8.2 does: a `SUBPLAN` over an `OR` of
`CLUSTERED_IXSCAN`s, each bounded by the `_id`s its branch names, in place of
one `COLLSCAN` of the whole collection.

#### Fixed

- `{$or: [{_id: {$gt: 8}}, {_id: {$lt: 2}}]}` on a clustered collection reads
  two bounded scans (4 documents examined of 10, as mongod), not all of it.
  A branch naming no `_id` still makes the whole `$or` one `COLLSCAN`.

Fixes RM-817 (tests/backlog/test_rm_clustered_explain.py::test_an_or_of_id_ranges_is_an_or_of_clustered_scans)
