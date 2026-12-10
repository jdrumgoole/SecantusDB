### A compound wildcard index is read by the planner, and `findAndModify` counts mongod's interrupt checks for more shapes

Compound wildcard indexes (`{y: 1, $**: 1}` and kin) are now planned, scanned and
read like any other index, `explain` examines the keys and makes the seeks `mongod`
8.2.11 does over them, and `validate` counts their multikey metadata keys. A
`findAndModify` of a view, a capped collection, a collection an upsert creates,
a query with candidate plans and a rooted `$or` prints `numInterruptChecks`.

#### Fixed

- A scan that takes in a document with nothing under the wildcard field meets its
  key before the keys of one path, and a scan whose bounds take in the multikey
  metadata key seeks past it once, however many paths hold arrays (RM-1115,
  `tests/backlog/test_rm_plan_enumerator_leftovers.py::test_a_scan_that_takes_in_a_leafless_key_or_a_metadata_key_seeks_as_mongod_does`,
  `...::test_a_range_over_a_compound_wildcard_index_seeks_and_examines_as_mongod_does`).
- `validate` counts the multikey metadata key of each array path a wildcard index
  holds among its `keysPerIndex`, plain `$**` and compound alike, an empty array's
  two keys included (RM-1115,
  `...::test_validate_counts_a_wildcard_indexs_multikey_metadata_keys`).
- The planner reads compound wildcard indexes: they were held back because stores
  written before RM-1115 lack the keys of a document with nothing under the
  wildcard field. **Store format 15**: a store in format 14 is refused by name,
  with dump-and-restore advice, as every earlier layout is.
- `findAndModify` counts the checks of an upsert that creates its collection (IDHACK,
  9), of a query with candidate plans or a rooted `$or` (the enumerator's, as for
  a `find`), of a view's refusal (a write round and the last-op waits, 12 or 14)
  and of a capped collection (a write that inserts, removes or resizes a record
  takes its `Metadata` lock, one check more) (RM-1103,
  `tests/backlog/test_rm_355_364.py::test_the_remaining_find_and_modify_shapes_count_their_interrupt_checks`,
  `...::test_a_find_and_modify_of_a_capped_collection_a_view_or_a_missing_one_counts_its_checks`).

Filed from these: RM-1121 (a hint to a compound wildcard index; one led by `$**`),
RM-1122 (the `planSummary` of an upsert that creates its collection).
