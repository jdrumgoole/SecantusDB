### Rust PG server: minting an oid no longer waits on the disk

`secantusd-pg` keeps its oid counter in memory, as PostgreSQL keeps
`nextOid` in shared memory, and writes it to the store once for every 8192
oids (PostgreSQL's `VAR_OID_PREFETCH`) instead of twice for every oid.

#### Fixed

- Each oid a statement minted (a table's, its row type's, a constraint's)
  cost two commits of the counter's row, and each commit synced the log:
  four disk waits for every `CREATE TABLE`, inside a transaction block too,
  where PostgreSQL flushes nothing before `COMMIT`. Measured with strace on
  CI's runner: 32 of the 161 syncs eight `CREATE TABLE`s in one block made.
  A clean shutdown records the exact next oid, as PostgreSQL's shutdown
  checkpoint does, so a restart skips none; a crash skips the rest of the
  last reservation. Fixes RP-1876 in part
  (`tests/backlog/test_rp_1876.py::test_a_clean_restart_skips_no_oid`);
  WiredTiger's own syncs as it creates a table's files remain.
