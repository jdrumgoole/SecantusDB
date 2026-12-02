### `collMod` refuses what `mongod` refuses of a time-series collection

The Rust MongoDB server applied several `collMod` commands that `mongod`
8.2.11 refuses. It now refuses them, with `mongod`'s codes and messages.

#### Fixed

- A `timeseries` change beside any other option is refused (72) before the
  namespace is looked for, so on any collection, view or missing name. The
  shapes of `timeseries`, `pipeline` and `index` (its unknown fields and the
  type of its `expireAfterSeconds`) are checked before that. A `timeseries`
  that is not an object was ignored.
  Fixes RM-905 (`tests/backlog/test_rm_found_rm740.py::test_collmod_refuses_timeseries_with_another_option`,
  `tests/backlog/test_rm_found_rm905.py::test_a_timeseries_change_stands_alone`).
- An index `expireAfterSeconds` on a time-series collection is refused (72),
  before the index is looked for. An index field given as null is one not
  given, and a dry run of an index change without `unique` is refused with
  its own message.
  Fixes RM-906 (`tests/backlog/test_rm_found_rm740.py::test_collmod_refuses_a_time_series_ttl_index_expiry`,
  `tests/backlog/test_rm_found_rm905.py::test_a_time_series_ttl_index_expiry_is_refused_first`).
- One `collMod` no longer both prepares an index and converts it to unique,
  one refused for its `unique` no longer keeps its new expiry, and
  `prepareUnique` is refused on a time-series collection's index.
  Fixes RM-999 (`tests/backlog/test_rm_found_rm905.py::test_collmod_does_not_prepare_and_convert_at_once`,
  `test_collmod_refuses_to_prepare_a_time_series_index`).
- A `collMod` of `system.buckets.*` is refused (73), whether or not it exists.
  Fixes RM-1000 (`tests/backlog/test_rm_found_rm905.py::test_collmod_refuses_a_buckets_collection`).
