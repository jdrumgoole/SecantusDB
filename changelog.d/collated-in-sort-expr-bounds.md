### Collated `$in` lists, sorts and `$expr` bounds are mongod's

The planner reads a collation the way mongod 8.2.11 does: an `$in` list is sorted and de-duplicated by the collator, a collated index serves a sort and covers a projection on the fields whose bounds hold no string, and an `$expr` comparison of a string bounds a collated index.

#### Fixed

- `$in` lists under a collation are sorted by the collator, the first of equal members kept (`["x", "X"]` at strength 2 is `{$eq: "x"}`), in `parsedQuery`, the plan's filter, query hashes and a `$lookup`'s `InList`. Fixes RM-10070 (tests/backlog/test_rm_1087_collated_lookup.py::test_a_collated_in_list_is_sorted_and_deduplicated_by_the_collator, ::test_a_lookup_behind_a_collated_in_list_of_strings_is_explained_as_sbe).
- Where an index's collation is not the query's, only the fields whose bounds can hold a string, document or array provide no sort or covered value (`computeSortsForScan`, `getFieldsWithStringBounds`), in `find` and `$lookup` plans alike. Fixes RM-10073 (tests/backlog/test_rm_1087_collated_lookup.py::test_a_collated_index_serves_a_sort_on_numbers_for_a_query_with_no_collation, ::test_a_collated_index_serves_the_sort_and_cover_of_its_number_bounds).
- An `$expr` comparison of a string reads a collated index of the query's own collation (`FETCH` over `IXSCAN`). Fixes RM-10083 (tests/backlog/test_rm_1087_collated_lookup.py::test_an_expr_comparison_of_a_string_bounds_a_collated_index).
