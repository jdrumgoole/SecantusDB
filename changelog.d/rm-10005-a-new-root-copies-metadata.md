### A new root copies the metadata of the root it wraps, and a rank holds the key it was handed

`explain` memory figures for a window over a wrapped `$$ROOT` now follow the
metadata mongod's `$replaceRoot` / `$replaceWith` carry. The transformation
copies the input's metadata onto the new root (`copyMetaDataFrom`), so each
wrap level holds the sort key the query attached once more, and a rank
behind a storage-sized cache holds the key it was handed, as it does behind
a plain one, so an array key (a two-field `$sort`, or the empty pattern's)
counts its copies.

#### Fixed

- An `$_internalSetWindowFields` straight behind a wrap of `$$ROOT` with no
  `$sort` (one wrap, two, `$replaceWith`, a wrap with more fields), and behind
  a `$sort` on several fields, reports mongod's `maxTotalMemoryUsageBytes`.
  Fixes RM-10005
  (tests/backlog/test_rm_found_2026_12_13_rm1100.py::test_an_unsorted_wrap_ahead_of_an_internal_window_holds_the_scanned_key,
  ::test_each_wrap_level_and_an_array_key_hold_the_key_once_more).
- A `$sort` behind a wrap followed by a `{$meta: "sortKey"}` read counts the
  key the query attached to the wrapped document. Fixes RM-1099 in part
  (tests/backlog/test_rm_found_2026_12_09_rm893.py::test_a_wrap_a_sort_and_a_sort_key_read_hold_the_scanned_sort_key);
  the `$project` form stays open under RM-1099.
- Filed, not fixed: RM-10006 (an `$addFields` ahead of an unsorted internal
  window); RM-830 stays open, with the reason in the backlog.
