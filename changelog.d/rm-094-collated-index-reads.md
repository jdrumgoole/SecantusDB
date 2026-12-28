### A query under a collation reads the index built with that collation

On the Rust MongoDB server, a `find`, `count`, `update` or `delete` that
carries a collation now reads an index whose collation is the same one, as
`mongod`'s planner does, instead of scanning the whole collection. Before
this, any command-level `collation` forced a collection scan even when a
matching collated index existed: answers were right, but slow on a large
collection. `numericOrdering` indexes are read the same way, in the order
`mongod` 8.2.11 returns (`"10"` before `"010"`).

#### Fixed

- Equality, `$in`, ranges, compound keys and sorts under a collation read
  the index keyed by that collation; an index of plain keys, or one keyed by
  another collation, is not read for them. Under a collation an `_id`
  equality is no longer a point lookup, and a regex reads every string of
  the index, since a collation's keys do not keep a prefix's strings
  together. Partial indexes are not read under a collation. Fixes RM-003 and
  most of RM-094 (`crates/secantus-storage/tests/collated_routing.rs`); a
  hinted query under a collation still scans, and RM-094 now records only
  that.
