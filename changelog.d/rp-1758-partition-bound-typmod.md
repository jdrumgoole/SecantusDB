### A partition bound is coerced to the key's type modifier

The Rust PostgreSQL server now coerces each partition-bound datum to the
key column's type and modifier as an assignment, as
`transformPartitionBoundValue` does.

#### Fixed

- Under a `numeric(10,1)` key, `FROM (1.54) TO (2)` is stored as
  `FROM (1.5) TO (2.0)` and a row of `1.5` routes into it; an over-long
  `varchar(n)` / `char(n)` datum is refused 22001 rather than kept.

Fixes RP-1758 (tests/backlog/test_rp_found_rp1437.py::test_a_bound_is_coerced_to_the_keys_typmod)
