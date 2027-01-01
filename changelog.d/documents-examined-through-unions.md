### `secantusd-mdb` counts the documents a union or a join examined as mongod does

`keysExamined` and `docsExamined`, in the profiler and the slow-query line,
now match MongoDB for pipelines with `$unionWith`. MongoDB adds what a union
examined when it runs out, and again when a later `$group`, `$bucketAuto`,
`$limit` or `$facet` closes it, in the command or in the `getMore` that gets
there.

The comparison also found a wrong result. A `$unionWith` whose pipeline was
followed by a blocking stage read its collection in storage order, not in the
order of the index its query uses, so a `$limit` or a `$first` inside it could
pick other documents than MongoDB does.

#### Fixed

- A `$unionWith` pipeline reads in the order of its query plan.
- `keysExamined` and `docsExamined` of `$unionWith`, nested unions and a
  `$facet` behind one, and of their `getMore`s.
- The same counts for a time-series collection read by a pipeline that waits
  for every document, or from a `$lookup` or `$unionWith`.
- A `$lookup` over a time-series collection's documents reads the other
  collection once for each of them, as MongoDB does.
- A `$lookup` from an empty collection counts the scan MongoDB makes, and one
  from a missing collection counts none.
