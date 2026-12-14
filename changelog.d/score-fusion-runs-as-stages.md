### `$scoreFusion` runs as the stages mongod desugars it into

`$scoreFusion` (all but `normalization: "minMaxScaler"`) now expands in
`hybrid::expand` into its `$group`, `$addFields`, `$setMetadata` and `$sort`
stages and runs through `apply_pipeline`, so its group and sort report
memory as mongod 8.2.11 does.

#### Fixed

- Fixes RM-10007 (tests/backlog/test_rm_found_2026_12_14_rm830.py::test_a_score_fusions_group_and_sort_report_their_memory_as_mongod_does).
- A `$group` holds a `$first` of a document as the storage it shares, an
  `$addFields` of a nested spec writes the paths below it, and a
  `$mergeObjects` there copies the cache's values.

#### Filed, not fixed

- RM-10011 (`scoreDetails` sort size, `minMaxScaler`), RM-10012 (a fusion
  inside `$facet`). RM-10008, RM-10009 and RM-10010 stay open.
