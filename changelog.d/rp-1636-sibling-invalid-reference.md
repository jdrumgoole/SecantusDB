### An ON naming a sibling FROM item is an invalid reference

The Rust PostgreSQL server now answers an ON that names a table another FROM
item holds (`... from e join k on e.a = k.a, f join k k2 on e.a = k2.a`) as
PostgreSQL does: 42P01 `invalid reference to FROM-clause entry for table
"e"`, with the HINT that the entry exists but cannot be referenced from that
part of the query, rather than `missing FROM-clause entry`.

#### Fixed

Fixes RP-1636 (tests/backlog/test_rp_found_rp1314.py::test_a_sibling_items_name_is_an_invalid_reference)
