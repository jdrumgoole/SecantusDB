### A partial index serves every query its filter covers

Whether a query may read a partial index is now decided by a new check,
compared with a running `mongod` 8.2.11 over 115,250 pairs of a query and a
filter. The index is read where `mongod` reads it and
scanned past where `mongod` scans, with one exception: where two geometry
conditions made `mongod` read an index that lacks matching documents, this
server scans instead.

#### Fixed

- An `$in` implies a partial filter when every value in it does, an `$all`
  when any value in it does, an `$or` when every branch does, and a filter
  that is an `$or` or an `$in` is implied by an equality it names.
  `{y: {$in: [1, 2]}, z: 1}` and `{y: {$all: [1, 2]}}` over `{y: 1, z: 1}`
  partial on `{y: {$gt: 0}}` read the index; so do the same over a
  `{y: 1, $**: 1}` index.
- `$expr` with `$in` over constants, `$jsonSchema`'s `required`, `$nor` and
  a `$geoWithin` region inside the filter's now read the partial index too.
- A regular expression used as a value (`{$eq: /x/}`) and one used as a
  pattern (`{$in: [/x/]}`) no longer stand for each other.
- Fixes RM-10000 (`tests/backlog/test_rm_plan_enumerator_leftovers.py::test_a_partial_filter_is_implied_by_an_in_and_an_all_of_values_it_takes`,
  `test_partial_filter_implication_matches_mongod_on_more_shapes`).
