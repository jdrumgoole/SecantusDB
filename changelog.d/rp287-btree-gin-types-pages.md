### A btree_gin index over any type but an enum has its pages

A GIN index built with `btree_gin` over a `bytea`, `char(n)`, `name`,
`"char"`, `bit`, `varbit`, `money`, `uuid`, `inet`, `cidr`, `macaddr` or
`macaddr8` column, or a GIN index over an array of one, now has the pages
PostgreSQL gives it, so `pg_relation_size` reads its real size instead of
0. A SERIALIZABLE scan of such an array locks those pages instead of the
whole index, so fewer transactions fail to serialize. Only enums are
left. Tables holding several of these types were sized wrongly too.

#### Fixed

- `pg_relation_size` of a `btree_gin` index over any of these types (alone,
  in a multi-column index, or as an array's elements) read 0, and a
  SERIALIZABLE scan of an array of one locked the whole index.
  Fixes RP-287, part (tests/backlog/test_rp_btree_gin_types.py::test_a_btree_gin_index_over_each_type_has_its_pages, tests/backlog/test_rp_btree_gin_types.py::test_a_scan_of_an_array_of_each_type_locks_its_gin_pages, tests/backlog/test_rp_top10_found.py::test_a_btree_gin_bytea_index_has_its_pages)
- A GIN index over `interval` or `timetz` built in more than
  `maintenance_work_mem` came out too small: its keys, passed by
  reference, were not counted towards that memory.
  Fixes RP-287, part (tests/backlog/test_rp_btree_gin_types.py::test_a_gin_build_counts_its_by_reference_keys)
- The size of a table, and of its B-tree indexes, was wrong over `inet`,
  `cidr`, `bit` and `varbit` values, a `numeric` held with an exponent (110
  as `1.1E+2`) or more than 34 digits wide, and arrays of `numeric`,
  `jsonb`, `bytea`, `char(n)` and those types. An array's last element was
  not padded. `EXPLAIN ANALYZE` reported a sort of a `macaddr8` column as
  holding no tuples.
  Fixes RP-1506 (tests/backlog/test_rp_287_found.py::test_a_value_takes_its_datums_size_in_the_heap, tests/backlog/test_rp_287_found.py::test_a_macaddr8_is_passed_by_reference)
