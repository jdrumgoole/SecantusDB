### Rust MongoDB server: a `$facet`'s last facet counts its sorts twice, as mongod does

With two or more facets, mongod 8.2.11 counts the sorts of the last facet
(as written) twice in `metrics.query.sort.totalBytesSorted` and
`totalKeysSorted`; a single facet counts once. This server counted every
facet's sorts once.

#### Fixed

- A `$facet` of two or more facets adds its last facet's sorted keys and
  bytes a second time.

Fixes RM-1086 (tests/backlog/test_rm_found_2026_12_02_rm903.py::test_a_facet_with_two_sorting_facets_counts_mongods_bytes)
