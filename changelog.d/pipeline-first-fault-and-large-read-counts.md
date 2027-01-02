### The first fault of a pipeline, and what a large read examined (Rust MongoDB server)

A pipeline with more than one fault is refused for the one `mongod` 8.2.11
meets first, and what a pipeline examined no longer depends on whether its
documents fit in memory.

#### Fixed

- Nothing behind a refused stage is parsed: a fault in a later stage, or in a
  later stage of a `$facet`, `$lookup` or `$unionWith`, is not the one reported.
- A stage that a change stream may not run is refused after the stages' own
  faults, by the name `mongod` gives it.
- `$out` to a name `mongod` cannot create is refused when the replacement is
  renamed, so a pipeline that fails earlier reports its own error.
- `$facet` reads its whole input when every facet ends at a `$limit`, and a
  `$limit` behind a `$unionWith` stops a large read where `mongod` stops it.
- A `$unionWith` or `$lookup` whose pipeline only counts documents reads the
  index keys alone where an index answers its `$match`.
- Which of several misplaced stages is refused follows `mongod`: a walk in
  order, `$text`, first-only and last-only stages alike, after what a change
  stream may not run. `$changeStreamSplitLargeEvent` is refused inside
  `$lookup`, `$unionWith` and `$facet`, and the location a view's refusal of
  `$out` names counts the stages an alias runs as.
- A refused sort in a joined pipeline, met in a `getMore`, leaves no forced
  plan-cache entry behind.
