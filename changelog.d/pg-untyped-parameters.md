### PostgreSQL: a string parameter made of digits matched no text

A driver may send a string without saying its type, and psycopg does so for
every Python `str`. The server read such a parameter as a number whenever it
was written as one, whatever it was compared with. PostgreSQL reads it as a
literal, which takes its type from where it stands.

#### Fixed

- `where phone = %s` with `"5551234"` found no row, and an `UPDATE` or
  `DELETE` with that condition changed none, without an error. The same held
  for `in`, `<=`, `>=` and every other column type that is not a number:
  `varchar`, `char`, `bytea`, `date`, `timestamp`, `time`, `jsonb`, `bit`,
  `tsvector`, `citext` and domains over them. Released versions up to
  0.1.0-beta.22 have this.
- An enum, `bit`, `bytea`, `pg_lsn` or `citext` column refused a value made of
  digits, and a `"char"` column stored a different character.
- `2` was accepted as a boolean and `1.5` as a `bigint` (rounded). A boolean
  parameter sent with its type read any text it did not know as false.
- A value out of range for the column (`99999` for a `smallint`), or not in the
  type's format, is refused where it is compared too, as in PostgreSQL.
- A parameter in `in (...)`, `= any(...)`, `case`, `limit`, `offset` and
  `insert ... select` is described to the client with its column's type.
  Where two tables have the column, the one the name is qualified with decides.
