### A wrapped root counts the sort key the query attached to it

When a stage after a `$replaceRoot` / `$replaceWith` that builds its root
around `$$ROOT` ranks (`$rank`, `$denseRank`, `$documentNumber`) or reads
`{$meta: "sortKey"}`, mongod's query layer attaches a sort key to every
document it scans -- the pushed-down `$sort`'s, or an empty pattern's -- and
the new root holds that document, metadata and all. The Rust MongoDB server
now counts it in the window's `$sort` and the window's memory figures, as
mongod 8.2.11 does (952 and 1288 bytes for one wrapped `{_id, x}`, where it
gave 641 and 977).

#### Fixed

- Fixes RM-893 (tests/backlog/test_rm_found_2026_11_29_rm830.py::test_a_wrapped_root_is_sized_as_mongod_sizes_it,
  tests/backlog/test_rm_found_2026_12_09_rm893.py::test_a_wrap_from_a_scan_holds_the_empty_patterns_key,
  `aggregate::tests::a_wrapped_root_holds_the_sort_key_the_query_attached`).
- Filed RM-1098 (a window behind `$_internalInhibitOptimization` reports no
  memory) and RM-1099 (a field `$addFields` / `$project` sets to `$$ROOT`,
  and a wrap before a `{$meta: "sortKey"}` read, miss the same key).
