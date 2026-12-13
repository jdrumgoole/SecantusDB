### A window behind a sorted wrap, and a field holding `$$ROOT`, size their documents as mongod does

The memory figures `explain` reports for a window ranking over a wrapped
`$$ROOT` now follow the storage mongod holds. A `$_internalSetWindowFields`
behind `$_internalInhibitOptimization` ranks by the sort key its own `$sort`
writes, so its window reports its memory instead of nothing; an
`$_internalSetWindowFields` behind a `$sort` and a `$replaceRoot` that wraps
`$$ROOT` counts the wrapped document's storage, with the sort key the query
attached, and the `$group` after it that takes that wrapped field with
`$first` counts the shared storage in its accumulator memory, its output
size and the `$sort` behind it; an `$addFields` / `$set` that stores
`$$ROOT` in a field (directly, in an array or a document, at a dotted path,
or twice) holds the input's own storage, metadata and all.

#### Fixed

- A window behind `$_internalInhibitOptimization` no longer reports
  `maxTotalMemoryUsageBytes: 0`. Fixes RM-1098
  (tests/backlog/test_rm_found_2026_12_09_rm893.py::test_a_window_behind_an_inhibit_reports_its_memory).
- An `$_internalSetWindowFields` straight behind a `$sort` and a wrap of
  `$$ROOT`, the `$group` after it and the `$sort` after that report mongod's
  window, accumulator and sort sizes. Fixes RM-1100
  (tests/backlog/test_rm_found_2026_12_09_rm830.py::test_an_internal_window_behind_a_sorted_wrap_sizes_it_as_mongod_does).
- An `$addFields` that sets a field to `$$ROOT` holds the input's storage
  and its sort-key metadata. Fixes RM-1099 in part
  (tests/backlog/test_rm_found_2026_12_09_rm893.py::test_an_added_field_set_to_root_holds_the_scanned_sort_key);
  the `$project` form and the `$meta` read stay open under RM-1099, and
  RM-10005 is filed for a window behind an unsorted wrap.
