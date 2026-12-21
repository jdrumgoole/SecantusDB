### A partition's unique violation from COPY or UPDATE names the leaf's index

The Rust PostgreSQL server now names the partition's own constraint
(`t1_a_b_key`) in a 23505 raised by `COPY` into a partitioned table or one
of its partitions, and by `UPDATE` of a partition, as PostgreSQL does.
INSERT already did.

#### Fixed

- Fixes RP-1558 (tests/backlog/test_rp_found_rp1340.py::test_a_partitions_violation_names_the_leafs_constraint)
