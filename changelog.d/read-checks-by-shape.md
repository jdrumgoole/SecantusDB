### `secantusd-mdb` counts the checks and locks of more aggregations as mongod does

The slow-query line's `numInterruptChecks`, global lock grants and execution
admissions are now MongoDB's for `$unionWith` over views, time series and
missing collections, for the cursor behind a `$group` that reads index keys,
and for a `$lookup` whose sub-pipeline groups or reads a view.

Two planning differences found on the way are fixed as well. A query that
names `_id`, or another unique index's field, by equality and has a
projection now tries the other indexes it could use, so `explain` lists them
under `rejectedPlans` and the plan cache holds an entry; without a projection
an `$or` beside that field no longer adds a plan.

#### Fixed

- Slow-query counts of `$unionWith`, of a limited `$group`, of views and of
  `$lookup` sub-pipelines, their `getMore`s included.
- `explain` of an equality on a unique field beside other indexed fields:
  `rejectedPlans` with and without a projection.
- `explain` of `distinct` lists the plan that intersects two indexes.
- `explain` of a sorted `$group` that an index answers lists the plans that
  would have had to sort, and a sorted `$group` over several candidate
  indexes is shown inside the query plan.
- A plain `$lookup` and a sub-pipeline `$lookup` of the same shape share a
  cached plan, and a join on `_id` caches none.
