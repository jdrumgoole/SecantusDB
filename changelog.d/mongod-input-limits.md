### The Rust MongoDB server holds a request to `mongod`'s input limits

`mongod` bounds what one request may contain: how deeply a document nests, how
many components a field path has, how many stages a pipeline has and how far
pipelines nest. `secantusd-mdb` now applies the same limits at the same places
and answers with the same codes and messages, measured against `mongod` 8.2.11.

It also validates every document of a message before running the command, as
`mongod` does, so a malformed one is refused with 22 `InvalidBSON` naming the
field at fault, and nothing of its batch is stored.

#### Fixed

- **Document nesting.** A request may hold 200 levels (15 `Overflow` on
  `OP_MSG`, 22 on `OP_QUERY`), a stored document 180, and an aggregation
  result 200. The stored limit covers what updates, update pipelines and
  upserts make.
- **Field paths.** At most 200 components in an expression or a stage, 180 in
  a filter and 255 in an update or an index key. Paths are checked wherever a
  stage or command names one, before anything is read, so an invalid path is
  refused over a missing collection too: `$unwind`, `$unset`, `$graphLookup`,
  `$geoNear`, `$setWindowFields`, `$fill`, `$densify`, `$merge`, `$count`,
  `$facet`, `arrayFilters`, `$pull`, validators and
  `partialFilterExpression`.
- **Pipelines.** At most 1,000 stages and 20 levels of sub-pipeline. A
  pipeline of hundreds of stages is also planned faster: 900 `$set` stages
  took 2.0 s in a debug build and take 0.19 s.
- **Malformed BSON** was answered 2 `BadValue`, or 1 `InternalError` for an
  `insert`'s documents, with the decoder's own message.
- **Computed fields in a projection.** `find` dropped a computed field nested
  in an array it also kept, and `find` and `$project` placed computed nested
  fields after the document's own rather than where the parent stands.
- **`$unwind`'s `includeArrayIndex`** made one field named `"x.i"` for a dotted
  name, where `mongod` nests it, and returned the index as an int32, where
  `mongod` returns a long.
- Pinned by `tests/mongod_live/test_input_limits.py`.

#### Known differences

- `mongod` counts a stored document read whole (`$$ROOT`, a `$literal`, what a
  `$lookup` returns) as one level of the result it is put in. This server
  counts its real levels, so it refuses a result over 200 levels sooner.
