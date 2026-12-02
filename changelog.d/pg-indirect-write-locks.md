### The PostgreSQL server locks every table a write reaches, not only the ones it names

Until now `secantusd-pg` locked a table only when the client's SQL named it.
Other writes took no lock: one from a function, a DO block, a trigger, a
rule or a data-modifying CTE, one through a view, one routed into a
partition, one from a foreign key's CASCADE or SET NULL, and an UPDATE
reaching an inheritance child. So a CREATE INDEX on such a table went ahead
beside a transaction that had written it. Where the build had to key a row
that transaction changed, it waited without heeding `lock_timeout`.
PostgreSQL takes ROW EXCLUSIVE on every table a statement writes, so the
CREATE INDEX waits for the writer, and `lock_timeout` cancels the wait.
`secantusd-pg` now does the same.

A write that waited for a CREATE INDEX now also keeps the new index. A
function's insert that waited for a UNIQUE expression index used to leave
its row out of the index, and a later duplicate got in.

#### Fixed

- `secantus-pg`: a statement a function, a trigger, a rule, a CTE or a view
  runs takes ROW EXCLUSIVE on the table it writes, as the executor opens
  its result relation. A row routed into a partition, and a row an UPDATE
  or DELETE through a partitioned parent changes, lock the partition they
  reach. A foreign key's CASCADE, SET NULL and SET DEFAULT lock the
  referencing table, whether or not a row references the key. A CREATE
  INDEX on a partitioned table takes SHARE on every partition. In each
  case `lock_timeout` applies.
- `secantus-pg`: a write whose lock had to wait moves its running
  transaction onto a fresh snapshot at READ COMMITTED, as PostgreSQL takes
  in the committed catalog when it acquires a lock, so the write keeps an
  index made during the wait.
- `secantus-pg`: a foreign key's check takes ROW SHARE on the table it
  reads FOR KEY SHARE. An insert locks the referenced table, unless its key
  is NULL or the check is deferred. A NO ACTION or RESTRICT delete locks
  the referencing table, and NO ACTION locks the referenced one too.
- Fixes RP-1459 (`tests/backlog/test_rp_found_rp860.py::test_an_indirect_write_locks_the_table_it_writes`,
  `test_a_write_that_waited_for_an_index_keys_its_row`).
- Fixes RP-1772 (`tests/backlog/test_rp_found_rp860.py::test_a_foreign_key_check_locks_what_it_reads`).
- Files RP-1773: a statement a function or a view runs takes no lock on
  what it reads, and a function's write to a partitioned table does not
  lock that table. Files RP-1775: under REPEATABLE READ, a write leaves
  its row out of an index made after the transaction's snapshot.
