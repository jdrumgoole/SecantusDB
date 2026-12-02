### Rust PG server: `pg_get_partition_constraintdef` prints a partition's constraint

`pg_get_partition_constraintdef(partition)` was refused with 0A000. It now
answers as PostgreSQL's `get_partition_qual_relid` does, transcribed from
`partbounds.c`: a list bound's values as `= ANY (ARRAY[...])` (or ORed
equalities over an array key) with an `IS NULL` arm for a NULL value; a
range bound column by column, an equal leading column as `=` and the rest
as OR'd arms that MINVALUE / MAXVALUE end; a hash partition as
`satisfies_hash_partition(parent, modulus, remainder, keys...)`; a DEFAULT
partition as the NOT of every sibling's constraint, the list values sorted
and the range partitions in their bounds' order; and a sub-partition with
its ancestors' constraint first. The key is relabelled where PostgreSQL
relabels it (`(v)::text` for a `varchar` key, `(c)::inet` for a `cidr` one,
or a key compared under a collation not its own), the operators are its
operator class's (`~>=~` under `text_pattern_ops`), and each bound datum
prints as ruleutils prints a Const: typed and with its typmod
(`'a'::character varying(5)`, `'a  '::character(3)`), and with the
`COLLATE` it carries. A table that is no partition, or a DEFAULT partition
alone under its parent, answers NULL. Every shape was measured on
PostgreSQL 15.20.

#### Fixed

- `pg_get_partition_constraintdef` prints the partition constraint.
  Fixes RP-1437 (tests/backlog/test_rp_found_rp1228.py::test_pg_get_partition_constraintdef_prints_the_constraint, tests/backlog/test_rp_found_rp1437.py::test_multicolumn_range_partitions_and_their_default)
- `pg_get_expr(relpartbound)`, and a range bound's `empty range bound`
  detail, print each datum as ruleutils does: a `boolean` bare (it was
  `'true'`), a `char(n)` padded to its width, a `bigint`, `smallint` or
  `double precision` quoted.
  Fixes RP-1759 (tests/backlog/test_rp_found_rp1437.py::test_relpartbound_prints_datums_as_ruleutils_does)
- A `cidr` partition key takes `inet_ops`, as `GetDefaultOpClass` gives it
  (`partclass` was 0, no operator class).
  Fixes RP-1760 (tests/backlog/test_rp_found_rp1437.py::test_a_cidr_key_takes_inet_ops)

#### Known gaps

- A bound datum is not coerced to the key's type modifier, so under a
  `numeric(10,1)` key `from (1.54)` stays `1.54` and a row of `1.5` is
  refused where PostgreSQL routes it (RP-1758); the constraint prints the
  stored datum.
