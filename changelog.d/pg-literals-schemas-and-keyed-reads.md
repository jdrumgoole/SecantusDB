### PostgreSQL server: literals of every type, schema-qualified names, and keyed reads that use the key

A comparison with a literal now takes the literal's type from the column beside
it for every type. A `time`, `uuid`, `interval`, `macaddr` or range literal
written another way than the server stores it (`'9:00'`, an upper-case UUID)
found nothing. Names inside stored definitions keep the schema they were made
with, so an object found through one `search_path` is still the one used under
another.

#### Fixed

- Literals of `date`, `time`, `timetz`, `interval`, `uuid`, `macaddr`, `inet`,
  `cidr`, range and network types are read by the column's type before they are
  compared, in `=`, `IN`, `BETWEEN` and joins.
- `inet` and `cidr` input takes what PostgreSQL takes and refuses what it
  refuses; `timetz` values sort in PostgreSQL's order.
- Timestamps with microseconds match in joins, `IN (SELECT ...)`, and
  correlated sub-selects.
- Views, defaults, checks, index expressions and rules name their functions,
  types and tables with the schema they were found in, and so do
  `pg_get_viewdef`, `pg_get_indexdef` and `pg_get_ruledef`.
- Two indexes of one name in different schemas are told apart in the catalogs,
  and a trigger runs the function of the schema it was created with.
- `DROP SEQUENCE` refuses while a default depends on it, and `CASCADE` drops
  the default.
- Arrays of an enum and domains of another schema can be read and written.
- `CREATE TABLE AS` and `CREATE MATERIALIZED VIEW` take a column of an enum.

#### Changed

- A lookup by a composite key, by its leading columns, or by a leading column
  and a range of the next reads the index, not the table. So do `ORDER BY ...
  LIMIT` over an index's order, and `min` and `max`
  (`tools/probes/pg_corpora/`, recorded from PostgreSQL 15).
