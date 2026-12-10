### An index over two parallel arrays is refused, as mongod refuses it

Over a document such as `{a: [1, 2], b: [3, 4]}`, a compound index on `a` and
`b` could be built here and written to, though no document of that shape can be
indexed: `mongod` fails the build, and every write of such a document into a
collection that has the index, with `CannotIndexParallelArrays` (171). This
server now walks the keys of each document as `mongod`'s B-tree key generator
does and answers the same error and message, `cannot index parallel arrays [b]
[a]`, for a `createIndexes` over existing data (the build leaves no index
behind), an insert, update, replace, upsert, `findAndModify` or `bulkWrite`,
and inside a transaction.

#### Fixed

- `createIndexes` and writes refuse two key fields that reach two different
  arrays (171), and a positional path that is also a key of an array element
  (16746), over plain ascending and descending fields; arrays across
  documents, a 2dsphere or 2d index beside plain fields, and a document a
  partial filter leaves out stay allowed, as on `mongod` 8.2.11. A partial
  filter now also keeps a document it leaves out from the hashed and geo
  key checks of a write.
- The PostgreSQL server's store keeps its arrays as column values and is not
  refused (`StorageOptions::sql_rows`): a multi-column GIN index over array
  columns is built as before.
- Fixes RM-1110 (`tests/backlog/test_rm_parallel_arrays.py::test_a_build_over_parallel_arrays_fails_171`).
