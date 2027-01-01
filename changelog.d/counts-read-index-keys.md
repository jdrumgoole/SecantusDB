### Counts read index keys, not documents

A `count` with a `hint` read every matching document. It now counts the
index's keys, as MongoDB does. So does counting in an aggregation when a
`$skip` or a `$limit` comes first, or when the query has ranges on two indexed
fields.

What a read examined (`keysExamined`, `docsExamined`) now equals MongoDB
8.2.11's for scans over several ranges of an index
(`tests/mongod_live/test_examined.py`).

#### Fixed

- `count` with a `hint` fetched each document it counted.
- A `$count`, or a `$group` that reads no field, fetched documents behind a
  `$skip` or `$limit`, or over ranges on two fields of one index.
- `keysExamined` was one or more too high for many scans with an `$in`, a
  `$ne` or two ranges.
- A count that one run of index keys answers tried the query's other plans
  first, and left a plan cache entry MongoDB does not keep.
- A partial index named in a `hint` whose filter the query does not imply is
  read end to end, as `explain` on MongoDB shows.
