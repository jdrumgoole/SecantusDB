### Text search: `$text` and text indexes in the Rust MongoDB server

`secantusd-mdb` now builds text indexes and answers `$text` as `mongod` 8.2.11
does: the same words found, in the same fifteen languages, with the same
scores to the last digit. A search finds stems, phrases in quotes and
exclusions, orders by relevance with `{$meta: "textScore"}`, and runs in every
command that takes a filter.

The index is `mongod`'s own, on disk too: a store with a text index opens in
either server. A few searches with a `$text` in one branch of an `$or` and further
`$or`s nested in the others are refused (291) where `mongod` answers them.

#### Added

- **Text indexes** (`{title: "text"}`, `{"$**": "text"}`), with `weights`,
  `default_language`, `language_override`, `partialFilterExpression`, and
  fields before and after the text ones; kept up to date by every write, built
  over existing documents, and listed, validated and dropped like any other.
  `textIndexVersion` 3, the version `mongod` has made since 3.2; versions 1
  and 2 are refused by name.
- **`$text`** in `find`, `count`, `distinct`, `update`, `delete`,
  `findAndModify` and a pipeline's first `$match` (also inside `$lookup` and
  `$unionWith`), with `$language`, `$caseSensitive` and
  `$diacriticSensitive`, and inside `$and` and `$or`.
- **`{$meta: "textScore"}`** in projections, sorts, and the expressions of a
  pipeline.
- **`explain`** of a search: `TEXT_MATCH`, `TEXT_OR` and their counts.
- `tools/probes/text_search.py`, random searches compared with a live
  `mongod`.

#### Fixed

- `{$meta: ...}` is refused where `mongod` refuses it, stage by stage: a sort
  by metadata that has no order (31138), and a read of metadata no stage of
  the pipeline supplies (40218).
- An `$or` with a branch of several clauses reads its indexes in `mongod`'s
  order, which is also the order it returns documents in without a sort.
- `explain` counts only the keys between `min` and `max`, and no longer prints
  the predicates derived from an `$expr` inside an `$or`.
- A `2d` index with a collation is refused (67).
- A `$sort` by `randVal`, `searchScore` or `vectorSearchScore` behind a
  `$group` runs, ordering by a value no document has.
- The profile entry of an `update` or `findAndModify` that sorts says
  `hasSortStage`, and a `findAndModify` with `fields` lists its stages.
- `explain` of a plan over an `$or` or a multikey index: adjoining bounds are
  printed as one, `alreadyHasObj` counts the documents a `FETCH` was handed
  already read, a `$not` branch is planned in `mongod`'s order, and a
  predicate a covered index scan checks is shown on the `IXSCAN`.
