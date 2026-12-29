### Vector search: `$vectorSearch` in the Rust MongoDB server

`secantusd-mdb` now finds documents by meaning: a `vectorSearch` index over the
vectors an application stores, and `$vectorSearch` to find the nearest of them,
with MongoDB Atlas's commands, options and scores. With a self-managed `mongod`
this takes a second process, `mongot`; here the server does the work itself. A
search sees every write that came before it.

What the stage and the commands answer as part of `mongod` was measured on
8.2.11. What `mongot` decides -- the scores, the limits of an index definition,
the shape of a listing -- follows MongoDB's documentation, and was not compared
with a running `mongot`.

#### Added

- **`vectorSearch` indexes**: `createSearchIndexes`, `updateSearchIndex`,
  `dropSearchIndex` and `$listSearchIndexes`. `cosine`, `euclidean` and
  `dotProduct`; arrays of numbers and BSON binary vectors of `float32`, `int8`
  and packed bits; `filter` fields, `storedSource` and `hnswOptions`.
  `quantization` is accepted and listed, and the vectors are kept whole. A
  collection of more than 2,000 documents is indexed in the background.
- **`$vectorSearch`**, approximate (`numCandidates`, over an HNSW graph) and
  exact (`exact: true`), with `filter`; also inside `$unionWith`,
  `$rankFusion` and `$scoreFusion`, and in `explain`.
  `{$meta: "vectorSearchScore"}` reads the score.
- Refused by name: an index on a view or a clustered collection, `autoEmbed`
  fields, nested vectors, and `$search` with its index type `search`, which
  answers as a `mongod` without Atlas does (31082).
- `$score` runs in a change stream.

#### Changed

- Creating, updating or dropping a `vectorSearch` index, and
  `$listSearchIndexes`, no longer answer with the error that names Atlas.

#### Fixed

- **A change stream whose pipeline fails on an event ends with that error.** It
  returned the event as if the pipeline had not been there.
- A stage that a change stream does not permit is refused (20) before a stage
  that stands in the wrong place.
- `{$meta: "sortKey"}`, `{$meta: "score"}` and `{$meta: "scoreDetails"}` are
  read, or refused, where `mongod` does so behind a `$unionWith`, a `$facet`, a
  `$setWindowFields`, a `$densify` or a `$fill`; and a `$facet` no longer
  returns fields of the server's own (`__secantus_meta_...`).
- `$rankFusion` and `$scoreFusion` check their input pipelines in `mongod`'s
  order and with its messages.
- `$fill` with a `value` fills a missing field where `mongod` does, and
  `explain` lists the stages it becomes.
- A `$lookup` whose `let` fails says so as `mongod` does.
- A text index is multikey only from the first document with two terms.
- `explain` lists `{$getField: "a"}` with the document it reads.
- **`explain` with `executionStats` says that a pipeline failed**: the error of
  a stage, or `executionSuccess: false` with the error of the query's own
  filter. It answered with counts of zero. A `$geoNear` without an index is
  refused at every verbosity.
- `explain` lists the `$sort` of a `$rankFusion`'s input as `simple`, the empty
  `details` of a searched input as `[]`, and a window's sort by `randVal`.
- `queryShapeHash` of a `$setWindowFields` or `$fill` with a partition, sorted
  by a `$meta`.
- `{$expr: <expression>}` is taken where an expression is, and is that
  expression.
- `$listSearchIndexes` asks for its privilege on the whole database, and no
  longer for `find`.
- A `$sort` by metadata in front of stages that read only some fields is
  refused (16410) in the sub-pipeline of a `$lookup` or `$unionWith`, and in
  `explain`, as in the command's own pipeline.
- A `$unionWith` that a later `$limit` never reaches is not run.
