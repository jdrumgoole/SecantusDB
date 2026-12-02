### A failed CREATE INDEX CONCURRENTLY leaves an invalid index, and REINDEX rebuilds it

PostgreSQL commits a `CREATE INDEX CONCURRENTLY` index before it builds it.
If the build fails, on a key that errors or on a duplicate, the index stays
behind. It shows `indisvalid` and `indisready` false, keeps its name, and
psql's `\d` marks it `INVALID`. No write maintains it or is checked by it,
and no plan reads it. A REINDEX that succeeds makes it usable again. Here the
failed build left nothing, and its name was free. It now leaves the same
invalid index as PostgreSQL 15.20, and REINDEX treats that index as
PostgreSQL does.

#### Fixed

- A failed `CREATE INDEX CONCURRENTLY` leaves its index with `indisvalid`
  and `indisready` false and `indislive` true. Its name stays taken, and
  writes neither maintain it nor are checked by it. The planners, ON
  CONFLICT and SERIALIZABLE's page models pass it over. Storage keeps it as
  an index marked `ready: false`, built with no entries, which no write
  maintains and no plan reads. The MongoDB server links that storage change
  and skips such an index too. Fixes RP-1454
  (tests/backlog/test_rp_found_rp860.py::test_a_failed_concurrent_build_leaves_an_invalid_index)
- `REINDEX INDEX`, `TABLE`, `SCHEMA` and `DATABASE` build such an index
  from the rows and make it valid. If the build fails, the index stays as it
  was, and REINDEX TABLE takes back the indexes it had already built.
  `REINDEX ... CONCURRENTLY` of a table, schema or database skips it with
  PostgreSQL's WARNING, and its NOTICE when a table has no index left.
  `REINDEX INDEX CONCURRENTLY` builds a `<name>_ccnew` index beside it. A
  failure leaves that index invalid and names it in the error. On success
  the rebuilt index keeps its name and takes the new oid.
  (tests/backlog/test_rp_found_rp860.py::test_an_invalid_unique_index_checks_no_write,
  tests/backlog/test_rp_found_rp860.py::test_an_invalid_index_is_rebuilt_by_reindex,
  tests/backlog/test_rp_found_rp860.py::test_every_kind_of_build_leaves_an_invalid_index)
- CLUSTER and `ALTER TABLE ... CLUSTER ON` refuse an invalid index with
  0A000. `ADD PRIMARY KEY USING INDEX` refuses one with 55000 `index "i" is
  not valid`. `CREATE INDEX CONCURRENTLY` now refuses a transaction block
  (25001) and a partitioned table (0A000), and `REINDEX CONCURRENTLY`
  refuses a transaction block. All three were accepted before.
  (tests/backlog/test_rp_found_rp860.py::test_what_an_invalid_index_is_refused_for)
- Filed RP-1766: `ADD CONSTRAINT ... UNIQUE USING INDEX` ignores the index
  it names, and `ADD PRIMARY KEY USING INDEX`'s refusals carry no position.
- Filed RP-1767: `pg_get_indexdef(oid, 0, true)`, which `\d` prints, keeps
  an operator key's extra parentheses.
