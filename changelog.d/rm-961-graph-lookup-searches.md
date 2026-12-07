### `latencyStats` and `top` count each search a `$graphLookup` makes

The Rust MongoDB server counts an access of a `$graphLookup`'s `from`
collection for each search mongod 8.2.11 would make: one a depth of the walk,
for the frontier values its cache does not hold. The cache keeps what a
search found, across input documents, and not values nothing matched.

#### Fixed

- `$collStats` `latencyStats` and `top` counted no access of a
  `$graphLookup`'s collection; they now count mongod's searches.
  Fixes RM-961 (tests/backlog/test_rm_040_split.py::test_latency_stats_count_a_graph_lookups_searches)
