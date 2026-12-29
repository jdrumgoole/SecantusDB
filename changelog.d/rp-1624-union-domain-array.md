### A set operation of an array of a domain and its base's array

`select ad from u union all select a from u`, an array of a domain on one
side and its base's array on the other, was refused with 42804 on the Rust
PostgreSQL server. It now resolves as PostgreSQL's `select_common_type`
does: the two coerce each way, so the first side's type stands, and a side
converted to an array of a domain has each element checked against the
domain's constraints (23514).

#### Fixed

- Fixes RP-1624 (tests/backlog/test_rp_found_rp1353.py::test_union_of_a_domain_array_and_its_base_array, tests/backlog/test_rp_found_rp1353.py::test_union_into_a_domain_array_checks_its_elements)
