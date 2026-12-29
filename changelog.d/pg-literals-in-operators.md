### PostgreSQL: a quoted value takes its type from the operator it is in

#### Fixed

- `jsonb -> '0'` read an array's first element. The key is text there, and the
  answer NULL, as in PostgreSQL; an integer key into an object is NULL too.
- A condition comparing a `regclass`, `regtype` or another `reg*` column with a
  name (`where conrelid = 't'::regclass` in a join) found nothing in some
  queries. Such columns compare as the numbers they are.
- A unique index or primary key on an `interval` took `24 hours` beside `1 day`,
  which are equal.
- `- '5'` and `~ '5'` are refused as ambiguous, as in PostgreSQL.
