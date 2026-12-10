### A hint to a compound wildcard index, multikey ranges on a wildcard path and an upsert's `IDHACK` plan as `mongod` plans them

The Rust MongoDB server's planner now builds a hinted compound wildcard
index's plans as `mongod` 8.2.11 does and refuses what it refuses.

#### Fixed

- A read hinted to a compound wildcard index (`{y: 1, $**: 1}`,
  `{y: 1, z: 1, $**: 1}`, `{$**: 1, y: 1}`) was refused from the wildcard
  field's paths alone: `{y: 1}` (the entry that names no path, bounded on
  `y`) said "No query solutions" and `{x: 1}` was answered. It is refused
  exactly when the planner builds no bounded scan of any entry the index
  expands to, with the whole-index wording when that is one entry
  (a prefix field the query names counts as the entry that names no path).
- An entry of a path of an index with fields ahead of its wildcard field is
  planned only where its scan takes every predicate off the `AND`
  (`canOnlyAnswerWildcardPrefixQuery`), in place of the earlier count of
  "other fields".
- `{x: {$gte: 3, $lte: 5}}` over a wildcard index whose `x` is an array in
  some documents tries one plan per predicate, as a multikey `x_1` does
  (`[3, inf]` winning over a rejected `[-inf, 5]`), and a value
  `{x: {$elemMatch: {$gt: 2}}}` is an `IXSCAN`, not a `COLLSCAN`.
- A `findAndModify` upsert that creates its collection names `IDHACK` in its
  `planSummary`, not `EXPRESS_IXSCAN { _id: 1 }`.
- Fixes RM-1121 (`tests/backlog/test_rm_plan_enumerator_leftovers.py::test_a_hint_to_a_compound_wildcard_index_is_planned_as_mongod_plans_it`,
  `test_a_compound_wildcard_index_led_by_the_wildcard_field_plans_multikey_bounds_as_mongod_does`)
  and RM-1122 (`tests/backlog/test_rm_355_364.py::test_an_upsert_creating_its_collection_reports_idhack`).
  Files RM-10000 (a partial index's filter is not implied by an `$in` or
  `$all` of values it takes) and RM-10001 (an intermittent `the collection has
  no table` from an upsert that creates its collection).
