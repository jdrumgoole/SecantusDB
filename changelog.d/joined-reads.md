### `secantusd-mdb` reads joined collections through the plan mongod would use

`$graphLookup` and the pipeline form of `$lookup` now read the joined
collection through its indexes, for each document or each depth, instead of
comparing every document in memory. On a debug build with 3,000 documents on
each side, a `$graphLookup` of four depths over `_id` went from 9.4 seconds to
0.2, and a `$lookup` matching on a `let` variable from 3.3 seconds to 1.2.

What these reads examine is now in the command's `keysExamined` and
`docsExamined`, in the profiler and the slow-query log. Only the command's own
collection was counted.

#### Fixed

- `$graphLookup` with no `maxDepth` stopped after 100 depths. It now goes on
  to the end.
- `$graphLookup` whose `startWith` came to no value found the documents that
  hold null. It finds nothing, as on mongod.
- `$graphLookup` found nothing when `connectToField` was a path into an array
  of documents.
- A `depthField` with a dot in it is a path, not a field of that name.
- An expression that fails in `$graphLookup`'s `startWith` is reported with its
  own error, not as unsupported.
- `$graphLookup`'s searches count in `$indexStats`.
- The message for a constant expression that fails inside `$and`, `$or` or
  `$nor` has mongod's prefix for each level.
- An error met while mongod would be trying plans says so when a
  `$graphLookup` meets it, and names the command when a `$lookup` or a
  `$unionWith` does.
- An `$in` whose values are all equal is an equality to the planner and to
  `explain`, inside `$and`, `$or`, `$nor` and `$elemMatch` too:
  `{a: {$in: [3, 3], $ne: 3}}` reads nothing. The regexes of an `$in` are
  listed as they were written.
- `distinct` on a time-series collection reports what it examined in the
  profiler and the slow-query log.
- `numInterruptChecks` in the slow-query line of a `distinct` on a missing
  collection was one too many.
