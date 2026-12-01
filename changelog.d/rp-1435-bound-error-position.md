### A partition bound's error points at the datum PostgreSQL points at

On the Rust PostgreSQL server, a new partition whose bound overlapped a
sibling, was empty, or was a second DEFAULT was refused with no cursor
position. PostgreSQL 15.20 points at the datum its bound search stopped at:
the lower datum when the new range starts inside a partition, the upper one
when it reaches into the next, a list's first clashing value, and the bound
clause itself for a hash overlap or a DEFAULT. The bound check now follows
`check_new_partition_bound`'s own order (`partition_range_bsearch` over the
sorted bounds), so it reports the same position and the same partition, in
`CREATE TABLE ... PARTITION OF` and in `ALTER TABLE ... ATTACH PARTITION`.
A `CHECK` in `CREATE TABLE` that compares two explicit collations is now
42P21 at the conflicting `COLLATE` clause.

#### Fixed

- A bound error (42P17 overlap, empty range, second default; 42P16 wrong
  strategy) and a `CREATE TABLE` CHECK's collation conflict (42P21) carry
  PostgreSQL's cursor position. Fixes RP-1435
  (tests/backlog/test_rp_found_rp1228.py::test_a_bound_error_points_at_its_datum,
  tests/backlog/test_rp_found_rp1228.py::test_a_checks_collation_conflict_points_at_the_clause).
- An overlap names the partition PostgreSQL's bound search finds, not the
  first overlapping sibling by name. Fixes RP-1752
  (tests/backlog/test_rp_found_rp1435.py::test_an_overlap_names_the_partition_the_bound_search_finds).
- The detail of `every hash partition modulus must be a factor of the next
  larger modulus` reads `is not a factor of 8` / `is not divisible by 8`;
  it read `of modulus 8`. Fixes RP-1753
  (tests/backlog/test_rp_found_rp1435.py::test_a_hash_modulus_errors_detail_reads_as_postgresqls).
- `cannot specify NULL in range bound` is 42P17, as on PostgreSQL; it was
  42P16. Fixes RP-1754
  (tests/backlog/test_rp_found_rp1435.py::test_a_null_range_bound_is_an_invalid_object_definition).
