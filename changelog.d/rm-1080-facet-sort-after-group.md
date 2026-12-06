### A `$sort` in a `$facet` after a `$group` counts the bytes mongod does

The Rust MongoDB server sized each group a `$facet`'s `$sort` took as a
document read from the store, so `totalBytesSorted` came out at about half
mongod 8.2.11's (11,175 bytes against 20,650 for the top 50 of 300 groups).
A facet's sub-pipeline now runs behind the stages ahead of the `$facet`, so
its sort sizes each group as the `$group` built it, `$match`es between the
two included, as it does with no `$facet`.

#### Fixed

- Fixes RM-1080 (tests/backlog/test_rm_found_2026_12_02_rm903.py::test_a_facets_sort_after_a_group_counts_mongods_bytes)
- A `$match` between the `$group` and the `$facet` is covered by tests/backlog/test_rm_found_2026_12_02_rm903.py::test_a_facets_sort_after_a_group_and_a_match_counts_mongods_bytes
- Filed RM-1086: a `$facet` with two sorting facets counts one sort too few.
