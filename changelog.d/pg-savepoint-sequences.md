### A rolled-back change of a sequence leaves the sequence as it was

`secantusd-pg` lost a sequence when `ALTER SEQUENCE`, `TRUNCATE ... RESTART
IDENTITY` or `DROP SEQUENCE` with a new one of the same name was undone by
`ROLLBACK TO SAVEPOINT` or a PL/pgSQL exception block. Its catalog row went on
naming the storage relation the rollback had removed, so `nextval`, `DROP
SEQUENCE` and every insert into the table failed with `XX000`, for good, and a
read of `pg_class` closed the connection. No release has this fault: it came
with the change that gives a restarted sequence a new relation.

A sequence's old relation is now kept until no savepoint can bring it back, as
PostgreSQL unlinks a file at the commit, and its row is read and written
outside the transaction unless the transaction made it.

#### Fixed

- A sequence altered, restarted, dropped or renamed after a savepoint is as it
  was after `ROLLBACK TO`, with every value drawn meanwhile still used
  (`crates/secantus-pg/tests/sequences.rs`).
- `nextval` in a block that renamed a sequence or moved it to another schema
  is not undone by the block's ROLLBACK, which handed the values out again.
- A sequence's `last_value` read in a REPEATABLE READ block is the current one
  after the block has rolled back a change of the sequence.
- A sequence that cannot be read is an error for a query of `pg_class`,
  `pg_attribute`, `pg_sequence` or `pg_depend`: it closed the connection or
  left rows out.
- A `SELECT` from one table streams its rows again when some view, partitioned
  table or inheritance parent has a name that is part of a word in the query
  (a parent called `fr` matched every `from`).
