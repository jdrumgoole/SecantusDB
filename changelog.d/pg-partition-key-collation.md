### Rust PostgreSQL server: partition keys and CHECKs compare under their collation

A partition key's collation now decides which partition a row goes to,
which bounds overlap, and what `tableoid`, `ATTACH`, `DETACH` and a
`DEFAULT` partition see. Underneath, every stored condition (a CHECK, a
view's `WITH CHECK OPTION`, a row-level-security check, a partial index's
predicate) now compares as a `WHERE` does. **A CHECK over an enum, an
`inet` or a collated column may have stored rows that break it** on an
earlier version: re-check such tables. Partitions of a collated, enum or
network key made earlier may have bounds that now overlap or are empty,
and rows whose partition has changed. Drop and
recreate an index over such a condition, or a partial index with one.

#### Fixed

- A partition key's `COLLATE`, or its column's own, orders its bounds and
  routes its rows. They compared bytes: a row found no partition or the
  wrong one, overlapping partitions were created and good ones refused. A
  `text_pattern_ops` key still compares bytes, and a citext key as citext.
  Fixes RP-1228 (tests/backlog/test_rp_found_rp1091.py::test_a_range_key_routes_under_its_collation,
  tests/backlog/test_rp_found_rp1228.py::test_sibling_bounds_compare_under_the_keys_collation).
- A CHECK, `WITH CHECK OPTION` or partial unique index compares under its
  collation and in an enum's or network type's order. It compared the
  stored text, so it refused good rows and accepted bad ones.
  Fixes RP-1439 (tests/backlog/test_rp_found_rp1228.py::test_a_check_compares_as_a_where_does).
- Under an ICU collation, arrays compare element by element, and a
  `char(n)`'s padding takes no part.
  Fixes RP-1440 (tests/backlog/test_rp_found_rp1228.py::test_arrays_and_padded_strings_compare_under_a_collation).
- Range bounds of an enum, `inet` or `cidr` key are in the type's order;
  good ranges were refused as empty.
  Fixes RP-1441 (tests/backlog/test_rp_found_rp1228.py::test_enum_and_network_bounds_are_in_their_types_order).
- The detail of `no partition of relation ... found for row` shows an
  expression key's value, which was always `null`.
  Fixes RP-1442 (tests/backlog/test_rp_found_rp1228.py::test_an_unrouted_rows_detail_computes_an_expression_key).
- `DROP COLLATION` is refused (2BP01) for one a partition key uses, and
  `CASCADE` drops the table; `ALTER COLLATION ... RENAME` reaches the key.
  Both were allowed and left the key comparing bytes.
  Fixes RP-1448 (tests/backlog/test_rp_found_rp1228.py::test_a_partition_keys_table_depends_on_its_collation).
