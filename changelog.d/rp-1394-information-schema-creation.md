### Rust PG server: an `information_schema` written first on the path is where CREATE lands

An unqualified CREATE skipped `information_schema` wherever the search path
had it. It now lands there, as on PostgreSQL, where that schema is like any
other to a CREATE. A table, view or sequence made there is stored under its
own schema, read and written by its qualified or bare name, and listed in
`pg_class`, `pg_indexes` and `information_schema.tables` under
`information_schema`. A name one of the schema's own views has is taken
(42P07).

#### Fixed

- A type, domain, table, view or sequence created unqualified with
  `information_schema` first on the path is made there. It was 3F000 `no
  schema has been selected to create in`, or went to the path's next
  schema. Fixes RP-1394
  (tests/backlog/test_rp_found_rp1222.py::test_information_schema_is_creation_namespace).
- A table created as `information_schema.t` is made in that schema. It was
  made in `public`, where `pg_class` placed it, and its qualified name then
  found nothing (42P01). Fixes RP-1873
  (tests/backlog/test_rp_found_rp1394.py::test_written_information_schema_table_is_made_there).
