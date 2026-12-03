### A `CREATE TABLE` no longer lists every table's row type to place its own

Profiled on CI's x86_64 runner (RP-1100's diagnostic run), the time a
`CREATE TABLE` gained at 3,200 tables over an empty database was mostly
two walks over the whole catalog.

#### Fixed

- Placing a new table in the catalog page model looked up its row type's
  oid by building the list of every composite and row type, each with its
  fields, about 70% of what the statement gained with the schema. It is
  now found by a binary search of the `_id`-sorted type catalog, as
  `TypeCreate` reads `pg_type`'s name index.
- A transaction's end settled its deletions by reading every catalog page
  that held an unsettled deleter, which the catalog collects as it grows.
  It now reads only the pages that transaction marked (RP-1765 in part,
  RP-1100).
