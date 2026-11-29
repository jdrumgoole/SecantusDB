### A read of a clustered collection is tried, cached and streamed as mongod does

A `find` on a clustered collection now goes through the plan trial and the
plan cache, as mongod 8.2 does, and its `CLUSTERED_IXSCAN` streams: it seeks
the near end of the `_id` range and stops at the first document past the far
end, examining what mongod examines.

#### Fixed

- A contested read of a clustered collection (`{_id: {$gt: 1}, x: 3}` beside
  an `x_1` index) left nothing in `$planCacheStats`; it now leaves mongod's
  active entry. Clustered collections stream by their `_id` KeyString
  RecordIds (a new `Storage::cluster_key` in the shared storage crate, which
  the PostgreSQL server also links).

Fixes RM-819 (tests/backlog/test_rm_clustered_explain.py::test_a_contested_read_of_a_clustered_collection_is_cached)
