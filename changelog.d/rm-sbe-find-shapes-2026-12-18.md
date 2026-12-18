### Rust MongoDB server: more `find` shapes explained as mongod's SBE plans

Under `queryFramework: "sbe"` the Rust server now prints the slot-based plan mongod 8.2.11 builds for seven more `find` shapes that it used to explain in the classic form: a sort on index keys below a fetch, two sort keys under one root field, projections of paths (covered and sorted), a sort on a field a computing projection sets, a key filter on a key field the projection does not read, a `$regex` key filter, and a bound string written as `BSONElement::toString` writes it.

#### Fixed

- `secantus-commands` explain: Fixes RM-10074 (tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py::test_sort_of_keys_below_a_fetch), RM-10075 (::test_two_sort_keys_under_one_root, ::test_parallel_arrays_under_a_generated_sort_key_fail_as_mongod_fails), RM-10076 (::test_covered_and_sorted_projections_of_paths), RM-10077 (::test_a_sort_on_a_computed_field), RM-10078 (::test_a_key_filter_on_an_unread_field), RM-10079 and RM-10080 in the same file. The skip-with-limit slot order stays declined (RM-543).
