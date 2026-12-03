### Rust PG server: DROP SCHEMA drops a partition, and an owned sequence, with its table

`secantusd-pg` now reports a `DROP SCHEMA` as PostgreSQL does when the
schema holds a partition tree, an inheritance child or a serial column's
sequence. Objects that go with their table are left out of the notice and
the refusal.

#### Fixed

- A partition whose parent the drop also takes depends on that parent with
  `DEPENDENCY_AUTO`, so neither the CASCADE notice nor the RESTRICT refusal
  names it. They named it, and the CASCADE added a notice that it `does not
  exist, skipping`, as the parent's drop had already taken it. A view
  elsewhere over a partition is now reached through the parent, as
  PostgreSQL reaches it.
- An inheritance child dropped with its parent no longer adds a `does not
  exist, skipping` notice.
- A sequence a column owns (a `serial`'s, or one made `OWNED BY` a column)
  goes with its table, unnamed. It was listed in the notice.
- `CREATE TABLE ... INHERITS` from a partitioned table or from a partition
  is refused, 42809 `cannot inherit from partitioned table "p"` /
  `cannot inherit from partition "p1"`. Both were accepted.
- Fixes RP-1451 (`tests/backlog/test_rp_found_rp1229.py::test_drop_schema_cascade_drops_a_partition_with_its_parent`,
  `test_drop_schema_reaches_a_partitions_dependants_through_its_parent`,
  `test_drop_schema_cascade_drops_an_inheritance_child_once`).
- Fixes RP-1966 (`tests/backlog/test_rp_found_rp1451.py::test_drop_schema_does_not_name_an_owned_sequence`).
- Fixes RP-1967 (`tests/backlog/test_rp_found_rp1451.py::test_inherits_from_a_partition_tree_is_refused`).
  Files RP-1968: DROP TABLE of a partitioned table refuses, or notices,
  once per partition rather than once for the whole tree.
