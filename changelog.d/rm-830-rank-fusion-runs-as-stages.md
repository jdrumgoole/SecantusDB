### A `$rankFusion` runs as the stages mongod desugars it into

`explain` memory figures for a `$rankFusion` now come from the stages mongod
runs, not from code of the server's own. Each input pipeline that ranks by a
`$sort` ends in `$replaceRoot`, `$_internalSetWindowFields` and `$addFields`;
the fusion ends in `$group`, `$addFields`, a metadata stage, a `$sort` on
`{score: -1, _id: 1}` and a `$replaceRoot` of the first document. They run
through the same pipeline engine as any other stages, so the storage each
document holds is the one mongod's stages build. The results, `scoreDetails`,
`$scoreFusion` and the stages `explain` lists are unchanged.

#### Fixed

- A `$rankFusion` reports mongod's window (`maxTotalMemoryUsageBytes`), group
  (`maxAccumulatorMemoryUsageBytes`, `totalOutputDataSizeBytes`) and sort
  (`totalDataSizeSortedBytesEstimate`) figures, with and without
  `scoreDetails`, weights and more than two inputs. Fixes RM-830
  (tests/backlog/test_rm_found_2026_12_14_rm830.py::test_a_rank_fusions_stages_report_their_memory_as_mongod_does,
  tests/backlog/test_rm_found_2026_11_15_rm426.py::test_a_fusions_sort_reports_its_size_as_mongod_does).
- A per-document stage the engine streams behind a window
  (`$addFields`, `$project`, `$unset`, `$match`, `$replaceRoot` of a path) no
  longer drops the storages the window's documents carry, so a `$group`
  taking the wrapped root `$first` holds its metadata. Fixes RM-830
  (tests/backlog/test_rm_found_2026_12_14_rm830.py::test_a_window_a_score_and_a_union_ahead_of_a_group_keep_the_held_root).
- A `$unionWith` hands the storages of the documents ahead of it, and of
  those its pipeline made, to the stages after it.
- An `$addFields`, `$set` or `$unwind` that starts the storage ahead of an
  unsorted `$_internalSetWindowFields` holds the sort key the query attached,
  and a `$project` with a computed field builds each document in a
  `MutableDocument` of its own, its `$$ROOT` the input's storage less the
  metadata the output took. Fixes RM-10006
  (tests/backlog/test_rm_found_2026_12_14_rm10005.py::test_an_added_field_ahead_of_an_unsorted_internal_window_holds_the_key)
  and RM-1099
  (tests/backlog/test_rm_found_2026_12_09_rm893.py::test_a_project_field_set_to_root_holds_the_scanned_sort_key).
- A `$group`'s `$mergeObjects` output and the `$mergeObjects` an expression
  evaluates are storages built a field at a time, and a metadata stage's
  `scoreDetails` holds the cached field its expression names.

#### Filed, not fixed

- RM-10007 (`$scoreFusion`'s group and sort memory), RM-10008 (a `$sort`
  behind a fusion), RM-10009 (a `$match` behind a fusion moves ahead of its
  closing stages), RM-10010 (a fusion's own `$unionWith` inside a user's
  `$unionWith` is listed unprepared).
- A `$rankFusion` inside a `$facet`, or whose input has no `$sort`, keeps
  running in `secantus-core`'s own stages: the first has no sort key to rank
  by, and the answers and listings of both are mongod's.
