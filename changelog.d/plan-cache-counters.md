### `serverStatus` counts what the plan cache does

`serverStatus.metrics.query.planCache` was missing. It now says how many reads
found an entry in the plan cache, missed one or did not consult it, how many
query shapes the cache holds and about how many bytes, moved by the same
operations as on MongoDB 8.2.11.

Comparing those counters operation by operation showed where a read planned
its query differently from MongoDB, and those are fixed too. Two of them
could change an answer.

#### Added

- `serverStatus.metrics.query.planCache`: `totalQueryShapes`,
  `totalSizeEstimateBytes`, and `classic` and `sbe` hits, misses, skipped
  reads and replanned queries (`tests/mongod_live/test_plan_cache_counters.py`).

#### Fixed

- A `$group` by an indexed field lost its `null` group when the index was
  sparse: documents without the field are not in such an index, and it was
  read all the same.
- A `$group` with `$first` or `$last` could take its values from an index
  MongoDB tries and rejects, and so return another document's values. The
  index is now tried against the query's other plans, as MongoDB tries it.
- A `hint` was ignored by a `$group` an index can answer by itself.
- `explain` of a grouped query wrote an entry to the plan cache. It leaves
  the cache as it was.
- `$indexStats` counted an index twice for one aggregation with a `$lookup`
  or a blocking stage behind an indexed read.
- `explain` of a `$group` whose query several indexes could serve showed the
  older plan layout, without the `GROUP` stage.
