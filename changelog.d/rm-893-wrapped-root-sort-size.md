### A `$sort` after a `$replaceRoot` that builds its root counts that root as mongod does

The Rust MongoDB server sized a document built by a `$replaceRoot` /
`$replaceWith` expression object as plain BSON, so a `$sort` behind
`{$replaceRoot: {newRoot: {docs: "$$ROOT"}}}` reported about 40% of
mongod's `totalDataSizeSortedBytesEstimate`.

#### Fixed

- A new root an expression object builds is now a storage of its own, and
  a `$$ROOT` / `$$CURRENT` in it holds the input document's storage, as
  mongod's `Value` does: six `{_id, x}` documents sorted on `docs.x`
  report 2220 bytes, as mongod 8.2.11 does (864 before). Partly fixes
  RM-893 (`crates/secantus-core/src/aggregate.rs::tests::a_sort_counts_the_root_a_wrapping_document_holds`);
  the window stage's figures behind such a root stay open under RM-893.
