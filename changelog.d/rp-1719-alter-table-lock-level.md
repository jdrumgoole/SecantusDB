### ALTER TABLE takes the lock its actions need

The Rust PostgreSQL server took ACCESS EXCLUSIVE for every ALTER TABLE, so
VALIDATE CONSTRAINT, SET WITHOUT CLUSTER or ENABLE TRIGGER waited for every
reader, and each took an xid even when it changed nothing. It now takes
PostgreSQL's `AlterTableGetLockLevel` level, the strongest any action
needs, and an ALTER that changes nothing writes no catalog row.

#### Fixed

- SHARE UPDATE EXCLUSIVE for SET STATISTICS, column options, CLUSTER ON /
  SET WITHOUT CLUSTER, VALIDATE CONSTRAINT, ATTACH PARTITION, DETACH
  PARTITION CONCURRENTLY / FINALIZE and the reloptions registered at that
  level; SHARE ROW EXCLUSIVE for ENABLE / DISABLE TRIGGER and ADD FOREIGN
  KEY; ACCESS EXCLUSIVE for the rest.

Fixes RP-1719 (tests/backlog/test_rp_found_rp1418.py::test_alter_table_takes_the_lock_its_actions_need)
