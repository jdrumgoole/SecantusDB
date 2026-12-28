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
- **Partial filters.** At most 4 levels (67 `CannotCreateIndex`), and two
  filters that parse alike (`{a: 1}`, `{$and: [{a: 1}]}`, an `$or` in another
  order) are one index, so making it again is no error.
- **`$min` / `$max` and comparisons of deeply nested values** took twice as
  long for each level; they take one pass.
- **`create`'s `idIndex`** was hardly checked: an unknown option, an option an
  `_id` index does not take, a missing name or a collation other than the
  collection's was accepted. An index key's value of a wrong type is named as
  `mongod` names it, and a `Decimal128` direction is accepted.
- **`$setWindowFields`** ignored an argument it did not know beside a window
  function, and answered "not supported" for a malformed one.
- **`$geoNear`** looks for its index before it judges `near`, and `$group` and
  `$mod` check their arguments in `mongod`'s order.
- **A value nested over 100 levels in an error message** is printed as
  `{ ... }`, or refused with 16150, where `mongod` does each.
- Pinned by `tests/mongod_live/test_input_limits.py`.

#### Known differences

- `mongod` counts a stored document read whole (`$$ROOT`, a `$literal`, what a
  `$lookup` returns) as one level of the result it is put in. This server
  counts its real levels, so it refuses a result over 200 levels sooner.
- A `$project` or `$addFields` 199 or 200 levels deep inside a `$lookup` or
  `$unionWith` pipeline is refused by `mongod`, which writes the sub-pipeline
  out again one level down, and answered here.
