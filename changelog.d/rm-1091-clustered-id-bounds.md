### Rust MongoDB server: two more clustered `_id` bounds read as mongod's

A clustered collection's `_id` compared to code with scope is now a
bounded `CLUSTERED_IXSCAN` from `Code("", {})` to MaxKey, as on mongod
8.2.11, not a collection scan; and an `$eq` of Decimal128 NaN under a
collation prints the double NaN as its `minRecord`.

#### Fixed

Fixes RM-1091 (tests/backlog/test_rm_1091_960.py::test_an_id_eq_decimal_nan_under_a_collation_prints_the_brackets_double, tests/backlog/test_rm_1091_960.py::test_an_id_against_code_with_scope_is_a_bounded_clustered_scan)
